//! Audio playback using [MS-RDPEA: Audio Output Virtual Channel Extension] over RDPSND.
//!
//! The backend lives inside the SVC processor, which must be `Send`, so it only forwards what the server
//! sends to the session loop; the loop hands it to the JS callback registered with the `audio_playback`
//! extension, which plays it.
//!
//! Compressed sound is preferred, to save bandwidth: AAC when the page decodes it itself (listed with the
//! `audio_codecs` extension; about 100 kbit/s from Windows), otherwise MS or IMA ADPCM decoded here into
//! PCM (a quarter of PCM's size on the wire). Uncompressed PCM is used when the server offers neither,
//! and low-quality formats (A-law, mu-law, mono or low-rate ADPCM) only when nothing else is offered.
//!
//! When the callback returns a number, it is taken as the milliseconds of audio the page has queued, which
//! the Wave Confirm PDUs report so the server can keep sound in step with the picture.
//!
//! [MS-RDPEA: Audio Output Virtual Channel Extension]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::borrow::Cow;
use std::sync::Arc;

use futures_channel::mpsc;
use ironrdp::rdpsnd::client::RdpsndClientHandler;
use ironrdp::rdpsnd::codec::AudioDecoder;
use ironrdp::rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, VolumePdu, WaveFormat};
use tracing::{debug, warn};
use wasm_bindgen::JsValue;

use crate::session::RdpInputEvent;

/// The compressed format a page can decode itself: AAC-LC, as Windows sends `WAVE_FORMAT_AAC_MS` (raw
/// frames without an AudioSpecificConfig, or ADTS).
pub(crate) const AAC: &str = "aac";

/// What the RDPSND backend forwards to the session loop.
#[derive(Debug)]
pub(crate) enum AudioMessage {
    /// A block of interleaved 16-bit little-endian PCM.
    Wave {
        sample_rate: u32,
        channels: u16,
        data: Vec<u8>,
    },
    /// One frame of a compressed format the page decodes itself (see [`AAC`]).
    Encoded {
        codec: &'static str,
        sample_rate: u32,
        channels: u16,
        data: Vec<u8>,
    },
    /// Server volume, 0..=0xFFFF per channel, on the logarithmic scale defined by [MS-RDPEA §2.2.2.2].
    ///
    /// [MS-RDPEA §2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/d58d4d57-cb36-453a-866f-86beacc6d79b
    Volume { left: u16, right: u16 },
    /// Playback closed or format negotiation started, including initial negotiation before any audio.
    Close,
}

/// How much audio the page has queued, as its callback last reported, shared between the session loop
/// (which calls the callback) and the RDPSND backend (which reports it in Wave Confirm PDUs).
#[derive(Debug, Clone, Default)]
pub(crate) struct PlaybackLatency(Arc<AtomicU32>);

impl PlaybackLatency {
    /// Stores a callback's return value, when it is a number of milliseconds.
    pub(crate) fn store(&self, queued_ms: &JsValue) {
        if let Some(ms) = queued_ms.as_f64().filter(|ms| ms.is_finite()) {
            #[expect(
                clippy::as_conversions,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to 0..=10 000 first"
            )]
            let ms = ms.clamp(0.0, 10_000.0) as u32;
            self.0.store(ms, Ordering::Relaxed);
        }
    }

    fn get(&self) -> Duration {
        Duration::from_millis(u64::from(self.0.load(Ordering::Relaxed)))
    }
}

/// How the page gets a format's audio, if it can play it at all. The best route the server offers is
/// the only one advertised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Route {
    /// Decoded by the page (AAC): the smallest.
    Page,
    /// Decoded here (ADPCM), good quality: stereo at 32 kHz or more.
    Decoded,
    /// Uncompressed 16-bit PCM, one of [`WasmAudioBackend::get_formats`].
    Pcm,
    /// Decoded here, but low quality (A-law, mu-law, mono or low-rate ADPCM).
    LowQuality,
}

#[derive(Debug)]
pub(crate) struct WasmAudioBackend {
    tx: mpsc::UnboundedSender<RdpInputEvent>,
    formats: Vec<AudioFormat>,
    /// Whether the page decodes AAC.
    aac: bool,
    latency: PlaybackLatency,
    /// The decoder of the last format decoded here.
    decoder: Option<(AudioFormat, AudioDecoder)>,
}

impl WasmAudioBackend {
    pub(crate) fn new(tx: mpsc::UnboundedSender<RdpInputEvent>) -> Self {
        // Uncompressed PCM: Web Audio plays it directly.
        let pcm = |rate: u32, channels: u16| AudioFormat {
            format: WaveFormat::PCM,
            n_channels: channels,
            n_samples_per_sec: rate,
            n_avg_bytes_per_sec: rate * u32::from(channels) * 2,
            n_block_align: channels * 2,
            bits_per_sample: 16,
            data: None,
        };
        Self {
            tx,
            formats: vec![pcm(48_000, 2), pcm(44_100, 2), pcm(22_050, 2)],
            aac: false,
            latency: PlaybackLatency::default(),
            decoder: None,
        }
    }

    /// The compressed formats the page decodes itself (`audio_codecs`); only [`AAC`] is known.
    #[must_use]
    pub(crate) fn with_page_codecs(mut self, codecs: &[String]) -> Self {
        self.aac = codecs.iter().any(|codec| codec == AAC);
        self
    }

    /// Where the session loop stores what the page reports queued.
    pub(crate) fn latency(&self) -> PlaybackLatency {
        self.latency.clone()
    }

    fn send(&self, message: AudioMessage) {
        if self.tx.unbounded_send(RdpInputEvent::Audio(message)).is_err() {
            debug!("Audio message dropped: the session loop is gone");
        }
    }

    fn route(&self, format: &AudioFormat) -> Option<Route> {
        // A channel count and rate the page plays, and that size no buffer from hostile values.
        if !((1..=2).contains(&format.n_channels) && (8_000..=96_000).contains(&format.n_samples_per_sec)) {
            return None;
        }
        if format.format == WaveFormat::AAC_MS {
            // WebCodecs decodes AAC at up to 48 kHz.
            return (self.aac && format.n_samples_per_sec <= 48_000).then_some(Route::Page);
        }
        if self.formats.contains(format) {
            return Some(Route::Pcm);
        }
        if !AudioDecoder::supports(format) {
            return None;
        }
        let adpcm = matches!(format.format, WaveFormat::ADPCM | WaveFormat::DVI_ADPCM);
        Some(
            if adpcm && format.n_channels == 2 && 32_000 <= format.n_samples_per_sec {
                Route::Decoded
            } else {
                Route::LowQuality
            },
        )
    }

    /// Decodes a format the page cannot play into 16-bit little-endian PCM.
    fn decode(&mut self, format: &AudioFormat, data: &[u8]) -> Option<Vec<u8>> {
        if self.decoder.as_ref().is_none_or(|(current, _)| current != format) {
            match AudioDecoder::new(format) {
                Ok(decoder) => self.decoder = Some((format.clone(), decoder)),
                Err(error) => {
                    warn!(%error, ?format, "No decoder for the audio format");
                    self.decoder = None;
                    return None;
                }
            }
        }
        let (_, decoder) = self.decoder.as_mut()?;
        let mut samples = Vec::new();
        if let Err(error) = decoder.decode(data, &mut samples) {
            // The blocks decoded before the error still play.
            debug!(%error, "Audio decoding failed");
        }
        Some(samples.iter().flat_map(|sample| sample.to_le_bytes()).collect())
    }
}

/// The browser's monotonic clock, with which the RDPSND processor measures how long it held each block.
pub(crate) fn clock() -> ironrdp::rdpsnd::client::Clock {
    #[cfg(target_arch = "wasm32")]
    {
        Box::new(|| {
            let milliseconds = web_sys::window()
                .and_then(|window| window.performance())
                .map_or(0.0, |performance| performance.now());
            Duration::from_secs_f64(milliseconds.max(0.0) / 1000.0)
        })
    }
    // Native test builds have no browser.
    #[cfg(not(target_arch = "wasm32"))]
    {
        let start = std::time::Instant::now();
        Box::new(move || start.elapsed())
    }
}

impl RdpsndClientHandler for WasmAudioBackend {
    fn get_flags(&self) -> AudioFormatFlags {
        // Without it, the server keeps its volume to itself.
        AudioFormatFlags::VOLUME
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        // Advertise only the best kind of format the server offers: what is advertised is what the
        // server chooses from, so this is how compressed sound is preferred. Compressed formats keep the
        // server's order (Windows lists its formats best first), PCM the client's.
        let Some(best) = server_formats.iter().filter_map(|format| self.route(format)).min() else {
            warn!("The server offers no audio format the page can play");
            return Vec::new();
        };
        let chosen: Vec<AudioFormat> = if best == Route::Pcm {
            self.formats
                .iter()
                .filter(|format| server_formats.contains(format))
                .cloned()
                .collect()
        } else {
            server_formats
                .iter()
                .filter(|format| self.route(format) == Some(best))
                .cloned()
                .collect()
        };
        debug!(?best, formats = chosen.len(), "Chose audio formats");
        chosen
    }

    fn wave(&mut self, format: &AudioFormat, _ts: u32, data: Cow<'_, [u8]>) {
        // Rdpsnd supplies a negotiated entry from choose_formats().
        let message = match self.route(format) {
            Some(Route::Page) => AudioMessage::Encoded {
                codec: AAC,
                sample_rate: format.n_samples_per_sec,
                channels: format.n_channels,
                data: data.into_owned(),
            },
            Some(Route::Pcm) => AudioMessage::Wave {
                sample_rate: format.n_samples_per_sec,
                channels: format.n_channels,
                data: data.into_owned(),
            },
            Some(Route::Decoded | Route::LowQuality) => match self.decode(format, &data) {
                Some(pcm) => AudioMessage::Wave {
                    sample_rate: format.n_samples_per_sec,
                    channels: format.n_channels,
                    data: pcm,
                },
                None => return,
            },
            None => {
                warn!(?format, "Skipping audio in a format the page cannot play");
                return;
            }
        };
        self.send(message);
    }

    fn playback_latency(&self) -> Duration {
        self.latency.get()
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        self.send(AudioMessage::Volume {
            left: volume.volume_left,
            right: volume.volume_right,
        });
    }

    fn set_pitch(&mut self, _pitch: PitchPdu) {}

    fn close(&mut self) {
        self.decoder = None;
        self.send(AudioMessage::Close);
    }
}

/// Converts a message to the JavaScript object documented in the [audio playback API].
/// Volume values are raw protocol levels divided by 65535, preserving their logarithmic scale.
/// They are not linear amplitude gains.
///
/// [audio playback API]: https://github.com/Devolutions/IronRDP/tree/master/web-client/iron-remote-desktop-rdp#audio-playback
pub(crate) fn to_js(message: AudioMessage) -> JsValue {
    let object = js_sys::Object::new();
    let set = |key: &str, value: JsValue| {
        let _ = js_sys::Reflect::set(&object, &JsValue::from_str(key), &value);
    };
    match message {
        AudioMessage::Wave {
            sample_rate,
            channels,
            data,
        } => {
            set("type", JsValue::from_str("wave"));
            set("sampleRate", JsValue::from(sample_rate));
            set("channels", JsValue::from(channels));
            set("data", js_sys::Uint8Array::from(data.as_slice()).into());
        }
        AudioMessage::Encoded {
            codec,
            sample_rate,
            channels,
            data,
        } => {
            set("type", JsValue::from_str("encoded"));
            set("codec", JsValue::from_str(codec));
            set("sampleRate", JsValue::from(sample_rate));
            set("channels", JsValue::from(channels));
            set("data", js_sys::Uint8Array::from(data.as_slice()).into());
        }
        AudioMessage::Volume { left, right } => {
            set("type", JsValue::from_str("volume"));
            set("left", JsValue::from(f64::from(left) / f64::from(u16::MAX)));
            set("right", JsValue::from(f64::from(right) / f64::from(u16::MAX)));
        }
        AudioMessage::Close => set("type", JsValue::from_str("close")),
    }
    object.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> (WasmAudioBackend, mpsc::UnboundedReceiver<RdpInputEvent>) {
        let (tx, rx) = mpsc::unbounded();
        (WasmAudioBackend::new(tx), rx)
    }

    fn next_audio(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> AudioMessage {
        match rx.try_recv() {
            Ok(RdpInputEvent::Audio(message)) => message,
            other => panic!("expected an audio event, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn advertises_stereo_16_bit_pcm_at_supported_rates() {
        // oracle: mutant removing an advertised PCM rate or changing preference order.
        // oracle: spec WAVEFORMATEX §Members defines the PCM byte rates and alignment.
        // https://learn.microsoft.com/en-us/windows/win32/api/mmreg/ns-mmreg-waveformatex
        let (backend, _rx) = backend();
        assert_eq!(backend.get_formats(), expected_formats());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn forwards_pcm_blocks_with_their_format() {
        // oracle: mutant dropping or corrupting the submitted PCM bytes or format metadata.
        let (mut backend, mut rx) = backend();
        let format = backend.get_formats()[1].clone();
        backend.wave(&format, 0, Cow::Borrowed(&[1, 2, 3, 4]));
        match next_audio(&mut rx) {
            AudioMessage::Wave {
                sample_rate,
                channels,
                data,
            } => {
                assert_eq!(sample_rate, format.n_samples_per_sec);
                assert_eq!(channels, format.n_channels);
                assert_eq!(data, [1, 2, 3, 4]);
            }
            other => panic!("expected a wave block, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn forwards_volume() {
        // oracle: mutant dropping or swapping the submitted left and right volume levels.
        let (mut backend, mut rx) = backend();
        backend.set_volume(VolumePdu {
            volume_left: 0x8000,
            volume_right: 0xFFFF,
        });
        match next_audio(&mut rx) {
            AudioMessage::Volume { left, right } => {
                assert_eq!(left, 0x8000);
                assert_eq!(right, 0xFFFF);
            }
            other => panic!("expected volume, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn forwards_close() {
        // oracle: mutant dropping the playback-close notification.
        let (mut backend, mut rx) = backend();
        backend.close();
        match next_audio(&mut rx) {
            AudioMessage::Close => {}
            other => panic!("expected close, got {other:?}"),
        }
    }

    fn expected_formats() -> [AudioFormat; 3] {
        [
            AudioFormat {
                format: WaveFormat::PCM,
                n_channels: 2,
                n_samples_per_sec: 48_000,
                n_avg_bytes_per_sec: 192_000,
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            },
            AudioFormat {
                format: WaveFormat::PCM,
                n_channels: 2,
                n_samples_per_sec: 44_100,
                n_avg_bytes_per_sec: 176_400,
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            },
            AudioFormat {
                format: WaveFormat::PCM,
                n_channels: 2,
                n_samples_per_sec: 22_050,
                n_avg_bytes_per_sec: 88_200,
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            },
        ]
    }

    fn negotiated_audio() -> (
        ironrdp::rdpsnd::client::Rdpsnd,
        mpsc::UnboundedReceiver<RdpInputEvent>,
        Vec<AudioFormat>,
    ) {
        use ironrdp::rdpsnd::pdu::{self, ServerAudioOutputPdu};
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_svc::SvcProcessor as _;

        let (backend, mut rx) = backend();
        let formats = expected_formats();
        let mut compressed = formats[0].clone();
        compressed.format = WaveFormat::ADPCM;
        let mut eight_bit = formats[0].clone();
        eight_bit.bits_per_sample = 8;
        eight_bit.n_block_align = 2;
        eight_bit.n_avg_bytes_per_sec = 96_000;
        let mut rdpsnd = ironrdp::rdpsnd::client::Rdpsnd::new(Box::new(backend));
        let response = rdpsnd
            .process(
                &encode_vec(&ServerAudioOutputPdu::AudioFormat(pdu::ServerAudioFormatPdu {
                    version: pdu::Version::V8,
                    formats: vec![compressed, eight_bit, formats[1].clone(), formats[0].clone()],
                }))
                .expect("encode server formats"),
            )
            .expect("negotiate audio formats");
        let encoded = response[0].encode_unframed_pdu().expect("encode client formats");
        let pdu::ClientAudioOutputPdu::AudioFormat(client_formats) = decode(&encoded).expect("decode client formats")
        else {
            panic!("expected client audio formats");
        };
        // oracle: mutant omitting the reset notification before format negotiation.
        match next_audio(&mut rx) {
            AudioMessage::Close => {}
            other => panic!("expected close at negotiation, got {other:?}"),
        }
        rdpsnd
            .process(
                &encode_vec(&ServerAudioOutputPdu::Training(pdu::TrainingPdu {
                    timestamp: 0,
                    data: Vec::new(),
                }))
                .expect("encode training"),
            )
            .expect("complete audio training");
        (rdpsnd, rx, client_formats.formats)
    }

    fn send_wave(rdpsnd: &mut ironrdp::rdpsnd::client::Rdpsnd, format_no: u16) {
        use ironrdp::rdpsnd::pdu::{ServerAudioOutputPdu, Wave2Pdu};
        use ironrdp_svc::SvcProcessor as _;

        rdpsnd
            .process(
                &ironrdp_core::encode_vec(&ServerAudioOutputPdu::Wave2(Wave2Pdu {
                    timestamp: 0,
                    format_no,
                    block_no: 0,
                    audio_timestamp: 0,
                    data: Cow::Borrowed(&[0, 128, 255, 127]),
                }))
                .expect("encode wave"),
            )
            .expect("process wave");
    }

    fn assert_negotiated_wave(format_no: u16, expected_rate: u32) {
        let (mut rdpsnd, mut rx, _) = negotiated_audio();
        send_wave(&mut rdpsnd, format_no);
        match next_audio(&mut rx) {
            AudioMessage::Wave {
                sample_rate,
                channels,
                data,
            } => {
                assert_eq!(sample_rate, expected_rate);
                assert_eq!(channels, 2);
                assert_eq!(data, [0, 128, 255, 127]);
            }
            other => panic!("expected a negotiated wave, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn rdpsnd_negotiates_only_supported_pcm_formats() {
        // oracle: spec MS-RDPEA §2.2.2.2 restricts the client reply to common formats.
        // oracle: mutant changing the backend's supported formats or their preference order.
        let (_rdpsnd, _rx, formats) = negotiated_audio();
        assert_eq!(formats, expected_formats()[..2]);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn rdpsnd_dispatches_first_negotiated_pcm_format() {
        // oracle: spec MS-RDPEA §2.2.3.10 makes wFormatNo index the client's reply list.
        assert_negotiated_wave(0, 48_000);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn rdpsnd_dispatches_second_negotiated_pcm_format() {
        // oracle: spec MS-RDPEA §2.2.3.10 makes wFormatNo index the client's reply list.
        assert_negotiated_wave(1, 44_100);
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn rdpsnd_ignores_out_of_range_pcm_format_index() {
        // oracle: spec MS-RDPEA §2.2.3.10 defines wFormatNo as an index into the client's formats.
        // An index outside the negotiated client list must not reach the audio callback.
        let (mut rdpsnd, mut rx, _) = negotiated_audio();
        send_wave(&mut rdpsnd, 2);
        let result = rx.try_recv();
        assert!(
            matches!(result, Err(mpsc::TryRecvError::Empty)),
            "expected an open, empty audio queue, got {result:?}"
        );
    }
}

#[cfg(test)]
mod compressed_tests {
    use ironrdp::rdpsnd::codec::{AudioEncoder, ms_adpcm_format, mulaw_format};

    use super::*;

    fn backend(codecs: &[&str]) -> (WasmAudioBackend, mpsc::UnboundedReceiver<RdpInputEvent>) {
        let (tx, rx) = mpsc::unbounded();
        let codecs: Vec<String> = codecs.iter().map(|codec| (*codec).to_owned()).collect();
        (WasmAudioBackend::new(tx).with_page_codecs(&codecs), rx)
    }

    /// AAC as Windows offers it: `WAVE_FORMAT_AAC_MS` with no AudioSpecificConfig.
    fn aac(rate: u32) -> AudioFormat {
        AudioFormat {
            format: WaveFormat::AAC_MS,
            n_channels: 2,
            n_samples_per_sec: rate,
            n_avg_bytes_per_sec: 12_000,
            n_block_align: 4,
            bits_per_sample: 16,
            data: None,
        }
    }

    fn pcm44() -> AudioFormat {
        WasmAudioBackend::new(mpsc::unbounded().0).get_formats()[1].clone()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn advertises_only_the_best_kind_of_format_the_server_offers() {
        // oracle: MS-RDPEA §2.2.2.2: the server picks from the client's reply, so the reply decides
        // what is sent. Windows offers AAC, MS ADPCM, PCM and G.711 among others.
        let adpcm = ms_adpcm_format(2, 44_100, 2048);
        let low = ms_adpcm_format(1, 22_050, 512);
        let mulaw = mulaw_format(2, 44_100);
        let offered = [aac(44_100), adpcm.clone(), pcm44(), low.clone(), mulaw.clone()];
        for (case, codecs, offered, expected) in [
            (
                "AAC when the page decodes it",
                &["aac"][..],
                &offered[..],
                vec![aac(44_100)],
            ),
            (
                "ADPCM, decoded here, otherwise",
                &[][..],
                &offered[..],
                vec![adpcm.clone()],
            ),
            (
                "an unknown page codec changes nothing",
                &["opus"][..],
                &offered[..],
                vec![adpcm],
            ),
            (
                "PCM before low quality",
                &["aac"][..],
                &[low.clone(), pcm44(), mulaw.clone()][..],
                vec![pcm44()],
            ),
            (
                "low quality as a last resort",
                &[][..],
                &[low.clone(), mulaw.clone()][..],
                vec![low, mulaw],
            ),
            (
                "AAC above 48 kHz is not decodable",
                &["aac"][..],
                &[aac(96_000), pcm44()][..],
                vec![pcm44()],
            ),
            ("nothing playable", &["aac"][..], &[aac(96_000)][..], vec![]),
        ] {
            let (backend, _rx) = backend(codecs);
            assert_eq!(backend.choose_formats(offered), expected, "{case}");
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn hands_aac_frames_to_the_page_as_they_are() {
        let (mut backend, mut rx) = backend(&["aac"]);
        backend.wave(&aac(44_100), 0, Cow::Borrowed(&[0x21, 0x10, 0x05]));
        match rx.try_recv() {
            Ok(RdpInputEvent::Audio(AudioMessage::Encoded {
                codec,
                sample_rate,
                channels,
                data,
            })) => {
                assert_eq!((codec, sample_rate, channels), (AAC, 44_100, 2));
                assert_eq!(data, [0x21, 0x10, 0x05]);
            }
            other => panic!("expected an encoded frame, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn decodes_adpcm_into_pcm_for_the_page() {
        // oracle: ironrdp-rdpsnd's own decoder, which its tests check against the Windows codec.
        let format = ms_adpcm_format(2, 44_100, 2048);
        let tone: Vec<i16> = (0..2 * 4096)
            .map(|i| if (i / 2) % 100 < 50 { 8_000 } else { -8_000 })
            .collect();
        let mut encoded = Vec::new();
        AudioEncoder::new(&format).expect("encoder").encode(&tone, &mut encoded);
        let mut expected = Vec::new();
        AudioDecoder::new(&format)
            .expect("decoder")
            .decode(&encoded, &mut expected)
            .expect("decode");

        let (mut backend, mut rx) = backend(&[]);
        backend.wave(&format, 0, Cow::Borrowed(&encoded));
        match rx.try_recv() {
            Ok(RdpInputEvent::Audio(AudioMessage::Wave {
                sample_rate,
                channels,
                data,
            })) => {
                assert_eq!((sample_rate, channels), (44_100, 2));
                let samples: Vec<i16> = data
                    .chunks_exact(2)
                    .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
                    .collect();
                assert!(!samples.is_empty());
                assert_eq!(samples, expected);
            }
            other => panic!("expected decoded PCM, got {other:?}"),
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn asks_the_server_for_its_volume() {
        // oracle: MS-RDPEA §2.2.2.2: the server sends Volume PDUs only to a client with TSSNDCAPS_VOLUME.
        let (backend, _rx) = backend(&[]);
        assert!(backend.get_flags().contains(AudioFormatFlags::VOLUME));
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    fn field(message: &JsValue, name: &str) -> JsValue {
        js_sys::Reflect::get(message, &JsValue::from_str(name)).expect("read audio message field")
    }

    fn keys(message: &JsValue) -> Vec<String> {
        let mut keys: Vec<_> = js_sys::Object::keys(message.unchecked_ref::<js_sys::Object>())
            .iter()
            .map(|key| key.as_string().expect("string key"))
            .collect();
        keys.sort();
        keys
    }

    #[wasm_bindgen_test]
    fn wave_callback_contract() {
        // oracle: mutant renaming wave fields, changing data type, or corrupting PCM bytes.
        let message = to_js(AudioMessage::Wave {
            sample_rate: 44_100,
            channels: 2,
            data: vec![0, 128, 255, 127],
        });
        assert_eq!(keys(&message), ["channels", "data", "sampleRate", "type"]);
        assert_eq!(field(&message, "type"), "wave");
        assert_eq!(field(&message, "sampleRate"), 44_100);
        assert_eq!(field(&message, "channels"), 2);
        let data = field(&message, "data")
            .dyn_into::<js_sys::Uint8Array>()
            .expect("wave data is a Uint8Array");
        assert_eq!(data.to_vec(), [0, 128, 255, 127]);
    }

    #[wasm_bindgen_test]
    fn encoded_callback_contract() {
        // oracle: mutant renaming encoded fields, or handing the page something other than the frame.
        let message = to_js(AudioMessage::Encoded {
            codec: AAC,
            sample_rate: 44_100,
            channels: 2,
            data: vec![0x21, 0x10, 0x05],
        });
        assert_eq!(keys(&message), ["channels", "codec", "data", "sampleRate", "type"]);
        assert_eq!(field(&message, "type"), "encoded");
        assert_eq!(field(&message, "codec"), "aac");
        assert_eq!(field(&message, "sampleRate"), 44_100);
        assert_eq!(field(&message, "channels"), 2);
        let data = field(&message, "data")
            .dyn_into::<js_sys::Uint8Array>()
            .expect("encoded data is a Uint8Array");
        assert_eq!(data.to_vec(), [0x21, 0x10, 0x05]);
    }

    #[wasm_bindgen_test]
    fn the_queued_time_the_callback_returns_is_the_playback_latency() {
        // oracle: MS-RDPEA §3.2.5.2.1.6: Wave Confirm reports the render delay, here the page's queue.
        let latency = PlaybackLatency::default();
        assert_eq!(latency.get(), Duration::ZERO);
        latency.store(&JsValue::from(120.0));
        assert_eq!(latency.get(), Duration::from_millis(120));
        latency.store(&JsValue::UNDEFINED);
        assert_eq!(latency.get(), Duration::from_millis(120), "no number, no change");
        latency.store(&JsValue::from(f64::INFINITY));
        assert_eq!(latency.get(), Duration::from_millis(120));
        latency.store(&JsValue::from(1e9));
        assert_eq!(latency.get(), Duration::from_secs(10), "clamped");
        latency.store(&JsValue::from(-5.0));
        assert_eq!(latency.get(), Duration::ZERO);
    }

    #[wasm_bindgen_test]
    fn volume_callback_contract() {
        // oracle: mutant renaming volume fields, swapping channels, or changing normalization.
        for (left, right, expected_left, expected_right) in [
            (0, 0xFFFF, 0.0, 1.0),
            (0xFFFF, 0, 1.0, 0.0),
            (0x8000, 0x4000, 0.5000076295109483, 0.2500038147554742),
        ] {
            let message = to_js(AudioMessage::Volume { left, right });
            assert_eq!(keys(&message), ["left", "right", "type"]);
            assert_eq!(field(&message, "type"), "volume");
            let actual_left = field(&message, "left").as_f64().expect("numeric left volume");
            let actual_right = field(&message, "right").as_f64().expect("numeric right volume");
            assert!(
                (actual_left - expected_left).abs() < f64::EPSILON,
                "left: {actual_left}"
            );
            assert!(
                (actual_right - expected_right).abs() < f64::EPSILON,
                "right: {actual_right}"
            );
        }
    }

    #[wasm_bindgen_test]
    fn close_callback_contract() {
        // oracle: mutant changing the close event discriminator or adding unrelated fields.
        let message = to_js(AudioMessage::Close);
        assert_eq!(keys(&message), ["type"]);
        assert_eq!(field(&message, "type"), "close");
    }
}
