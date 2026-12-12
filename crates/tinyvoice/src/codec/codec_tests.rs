//! Internal codec boundaries, limits, and container-repair behavior.

use super::*;

#[test]
fn m4a_repair_rejects_invalid_muxer_output_without_panicking() {
    assert!(repair_m4a(Vec::new(), 1).is_err());
    assert!(repair_m4a(b"not an MP4".to_vec(), 1).is_err());
}

#[test]
fn m4a_sl_config_descriptor_has_its_required_predefined_byte() -> Result<()> {
    let (raw_m4a, duration_samples) = stereo_aac_muxed_fixture()?;
    let raw_esds_type = find_last(&raw_m4a, b"esds").ok_or_else(|| codec_error("missing esds"))?;
    let raw_esds_end = raw_esds_type - 4 + read_be_u32(&raw_m4a, raw_esds_type - 4)? as usize;
    let raw_descriptors = raw_m4a
        .get(raw_esds_type + 8..raw_esds_end)
        .ok_or_else(|| codec_error("truncated raw esds"))?;
    let raw_sl_config = raw_descriptors
        .windows(2)
        .position(|window| window == [0x06, 0x00])
        .ok_or_else(|| codec_error("missing raw SLConfig descriptor"))?;
    assert_eq!(
        &raw_descriptors[raw_sl_config..raw_sl_config + 3],
        &[0x06, 0x00, 0x00]
    );

    let m4a = repair_m4a(raw_m4a, duration_samples)?;
    let esds_type = find_last(&m4a, b"esds").ok_or_else(|| codec_error("missing esds"))?;
    let esds_start = esds_type - 4;
    let esds_end = esds_start + read_be_u32(&m4a, esds_start)? as usize;
    let descriptor_start = esds_type + 8;
    let descriptors = m4a
        .get(descriptor_start..esds_end)
        .ok_or_else(|| codec_error("truncated esds"))?;
    let sl_config = descriptors
        .windows(2)
        .position(|window| window == [0x06, 0x01])
        .ok_or_else(|| codec_error("missing SLConfig descriptor"))?;
    assert_eq!(&descriptors[sl_config..sl_config + 3], &[0x06, 0x01, 0x02]);
    assert!(
        probe(&m4a).is_ok(),
        "repaired M4A remains independently parseable"
    );
    Ok(())
}

#[test]
fn normalized_waveform_peak_uses_the_full_byte_range() {
    assert_eq!(normalized_peak_byte(0.0), 0);
    assert_eq!(normalized_peak_byte(0.5), 128);
    assert_eq!(normalized_peak_byte(1.0), 255);
    assert_eq!(normalized_peak_byte(2.0), 255);
}

#[test]
fn decoded_duration_limit_scales_with_input_sample_rate() {
    assert!(within_duration(8_000 * 300, 8_000));
    assert!(!within_duration(8_000 * 300 + 1, 8_000));
}

#[test]
fn aac_frame_padding_is_bounded_and_only_applies_to_the_decode_stage() {
    let five_minutes = 48_000usize * 300;
    assert!(within_duration_with_padding(
        five_minutes + AAC_FRAME_SAMPLES,
        48_000,
        AAC_FRAME_SAMPLES
    ));
    assert!(!within_duration_with_padding(
        five_minutes + AAC_FRAME_SAMPLES + 1,
        48_000,
        AAC_FRAME_SAMPLES
    ));
    assert!(!within_duration(five_minutes + 1, 48_000));
}

#[test]
fn five_minute_m4a_trims_real_aac_frame_padding_and_rejects_longer_duration() -> Result<()> {
    let exact = five_minute_silent_aac_fixture(48_000 * 300)?;
    assert_eq!(probe(&exact)?.duration_ms, 300_000);

    let over = five_minute_silent_aac_fixture(48_000 * 300 + 1)?;
    assert!(probe(&over).is_err());
    Ok(())
}

#[test]
fn m4a_duration_uses_the_selected_symphonia_track_id() -> Result<()> {
    let bytes = multi_track_aac_fixture()?;
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let source = MediaSourceStream::new(
        Box::new(Cursor::new(bytes.clone())),
        symphonia::core::io::MediaSourceStreamOptions::default(),
    );
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|error| codec_error(format!("test Symphonia probe failed: {error}")))?;
    let selected_track_id = format
        .default_track(symphonia::core::formats::TrackType::Audio)
        .ok_or_else(|| codec_error("test M4A has no default audio track"))?
        .id;
    let mp4 = mp4::Mp4Reader::read_header(Cursor::new(bytes.clone()), bytes.len() as u64)
        .map_err(|error| codec_error(format!("test MP4 parse failed: {error}")))?;
    let selected = mp4
        .tracks()
        .get(&selected_track_id)
        .ok_or_else(|| codec_error("Symphonia ID does not match MP4 track ID"))?;
    let other = mp4
        .tracks()
        .values()
        .find(|track| track.track_id() != selected_track_id)
        .ok_or_else(|| codec_error("test M4A is missing its second audio track"))?;
    assert_ne!(selected.duration(), other.duration());

    let (_, samples, rate, _) = decode_symphonia(&bytes, AudioCodec::M4aAac, "m4a")
        .map_err(|error| codec_error(format!("test M4A decode failed: {error}")))?;
    let expected = m4a_playable_samples(&mp4, selected_track_id, rate, usize::MAX)?;
    let other_expected = m4a_playable_samples(&mp4, other.track_id(), rate, usize::MAX)?;
    assert_ne!(expected, other_expected);
    assert_eq!(samples.len(), expected);
    let media_duration = selected.trak.mdia.mdhd.duration;
    let media_timescale = selected.trak.mdia.mdhd.timescale;
    assert_eq!(
        u128::try_from(expected).map_err(codec_error_from)?,
        u128::from(media_duration) * u128::from(rate) / u128::from(media_timescale)
    );
    Ok(())
}

#[test]
fn invalid_wav_sample_rates_and_channel_counts_are_rejected() -> Result<()> {
    let mut low_rate = audio::f32_mono_to_wav(&[0.2; 960], VOICE_RATE)?;
    low_rate[24..28].copy_from_slice(&1_000u32.to_le_bytes());
    low_rate[28..32].copy_from_slice(&2_000u32.to_le_bytes());
    assert!(probe(&low_rate).is_err());

    let mut many_channels = audio::f32_mono_to_wav(&[0.2; 9], VOICE_RATE)?;
    many_channels[22..24].copy_from_slice(&9u16.to_le_bytes());
    many_channels[28..32].copy_from_slice(&(48_000u32 * 9 * 2).to_le_bytes());
    many_channels[32..34].copy_from_slice(&(9u16 * 2).to_le_bytes());
    assert!(probe(&many_channels).is_err());
    Ok(())
}

#[test]
fn symphonia_rejects_the_dedicated_ogg_codec() -> Result<()> {
    let wav = audio::f32_mono_to_wav(&[0.2; 960], VOICE_RATE)?;
    assert!(decode_symphonia(&wav, AudioCodec::OggOpus, "wav").is_err());
    assert!(decode_symphonia(&wav, AudioCodec::M4aAac, "wav").is_err());
    Ok(())
}

#[test]
fn transcode_rejects_a_mismatched_source_declaration() {
    assert!(transcode(b"not a wav", AudioCodec::WavPcm16, AudioCodec::OggOpus).is_err());
}

#[test]
fn empty_silent_oversized_and_unsupported_codec_inputs_are_rejected() -> Result<()> {
    assert!(probe(b"").is_err());
    assert!(waveform(b"", 1).is_err());
    assert!(transcode(b"", AudioCodec::WavPcm16, AudioCodec::OggOpus).is_err());
    let oversized = vec![0; MAX_INPUT_BYTES + 1];
    assert!(probe(&oversized).is_err());
    assert!(transcode(&oversized, AudioCodec::WavPcm16, AudioCodec::OggOpus).is_err());

    let empty_wav = audio::f32_mono_to_wav(&[], VOICE_RATE)?;
    assert!(waveform(&empty_wav, 1).is_err());

    let silence = audio::f32_mono_to_wav(&vec![0.0; 960], VOICE_RATE)?;
    assert_eq!(waveform(&silence, 32)?, vec![0; 32]);
    assert!(transcode(&silence, AudioCodec::WavPcm16, AudioCodec::Mp3).is_err());
    assert!(encode_opus(&[]).is_err());
    assert!(encode_aac_m4a(&[]).is_err());
    Ok(())
}

#[test]
fn adts_splitter_rejects_bad_and_truncated_frames() {
    assert!(split_adts(b"not ADTS").is_err());
    assert!(split_adts(&[0xff, 0xf1, 0, 0, 0, 0]).is_err());
    assert!(split_adts(&[0xff, 0xf1, 0, 0, 0, 0, 0]).is_err());
}

#[test]
fn waveform_bucket_indices_use_wide_math_for_32_bit_audio_limits() -> Result<()> {
    let clip_samples = 23 * 48_000;
    let buckets = 4096;
    let (start, end) = waveform_bucket_range(clip_samples, buckets, buckets - 1)?;
    assert_eq!(start, (buckets - 1) * clip_samples / buckets);
    assert_eq!(end, clip_samples);

    let sample_count = usize::try_from(u32::MAX).map_err(codec_error_from)?;
    let index = buckets - 1;
    assert!(
        u32::try_from(sample_count)
            .map_err(codec_error_from)?
            .checked_mul(u32::try_from(index).map_err(codec_error_from)?)
            .is_none()
    );

    let expected_start = usize::try_from(
        (u128::try_from(index).map_err(codec_error_from)?
            * u128::try_from(sample_count).map_err(codec_error_from)?)
            / u128::try_from(buckets).map_err(codec_error_from)?,
    )
    .map_err(codec_error_from)?;
    let expected_end = usize::try_from(
        (u128::try_from(index + 1).map_err(codec_error_from)?
            * u128::try_from(sample_count).map_err(codec_error_from)?)
            / u128::try_from(buckets).map_err(codec_error_from)?,
    )
    .map_err(codec_error_from)?;
    assert_eq!(
        waveform_bucket_range(sample_count, buckets, index)?,
        (expected_start, expected_end)
    );
    Ok(())
}

#[test]
fn an_empty_ogg_opus_stream_has_no_playable_audio() -> Result<()> {
    let head = OpusHead {
        channel_count: 1,
        pre_skip: 0,
        input_sample_rate: VOICE_RATE,
        output_gain_q8: 0,
        mapping_family: 0,
        stream_count: 1,
        coupled_count: 0,
        channel_mapping: vec![0],
    };
    let bytes = OggOpusWriter::new(Vec::new(), head)
        .map_err(codec_error_from)?
        .finish()
        .map_err(codec_error_from)?;
    assert!(decode_opus(&bytes).is_err());
    Ok(())
}

#[test]
fn same_format_aac_transcode_normalizes_stereo_to_mono_48khz() -> Result<()> {
    let stereo = stereo_aac_fixture()?;
    let input = probe(&stereo)?;
    assert_eq!(input.codec, AudioCodec::M4aAac);
    assert_eq!(input.channels, 2);

    let mono = transcode(&stereo, AudioCodec::M4aAac, AudioCodec::M4aAac)?;
    let output = probe(&mono)?;
    assert_eq!(output.channels, 1);
    assert_eq!(output.sample_rate, 48_000);
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_transcode_produces_probeable_storage_audio_with_measured_duration() -> Result<()> {
    let samples: Vec<f32> = (0u16..8_000)
        .map(|index| {
            let phase = std::f32::consts::TAU * 440.0 * f32::from(index) / 8_000.0;
            phase.sin() * 0.5
        })
        .collect();
    let wav = audio::f32_mono_to_wav(&samples, 8_000)?;

    let amr = transcode(&wav, AudioCodec::WavPcm16, AudioCodec::AmrNb)?;
    assert!(amr.starts_with(b"#!AMR\n"), "AMR storage header is present");
    let info = probe(&amr)?;
    assert_eq!(info.codec, AudioCodec::AmrNb);
    assert_eq!(info.sample_rate, 8_000);
    assert_eq!(info.channels, 1);
    assert_eq!(info.duration_ms, 1_000);

    let decoded_wav = transcode(&amr, AudioCodec::AmrNb, AudioCodec::WavPcm16)?;
    let decoded_info = probe(&decoded_wav)?;
    assert_eq!(decoded_info.codec, AudioCodec::WavPcm16);
    assert_eq!(decoded_info.duration_ms, 1_000);
    assert!(waveform(&amr, 16)?.iter().any(|peak| *peak > 0));
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_storage_decode_matches_pinned_3gpp_reference_pcm() -> Result<()> {
    let encoded = include_bytes!("../../tests/fixtures/amr/amrnb_mode0.amr");
    let expected = include_bytes!("../../tests/fixtures/amr/amrnb_mode0_reference.pcm");
    let (codec, decoded, rate, channels) = decode_amr_nb(encoded)?;
    assert_eq!(codec, AudioCodec::AmrNb);
    assert_eq!(rate, AMR_NB_RATE);
    assert_eq!(channels, 1);
    assert_eq!(decoded.len(), expected.len() / 2);
    assert_eq!(probe(encoded)?.duration_ms, 500);
    let (reference_samples, reference_remainder) = expected.as_chunks::<2>();
    assert_eq!(reference_remainder, &[] as &[u8]);
    for (actual, reference) in decoded.iter().zip(reference_samples) {
        let pcm = i16::from_le_bytes([reference[0], reference[1]]);
        assert_eq!(actual.to_bits(), (f32::from(pcm) / 32_768.0).to_bits());
    }
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_storage_decode_handles_bad_quality_and_no_data_frames() -> Result<()> {
    let reference = include_bytes!("../../tests/fixtures/amr/amrnb_mode0.amr");
    let mut reader = AmrStorageReader::new(reference).map_err(codec_error_from)?;
    let mut frames = Vec::new();
    while let Some(frame) = reader.next_frame().map_err(codec_error_from)? {
        frames.push(frame);
    }
    frames[0].quality_ok = false;
    frames.push(AmrPayloadFrame::no_data());

    let encoded = storage::write(AmrVariant::NarrowBand, &frames).map_err(codec_error_from)?;
    let (codec, decoded, rate, channels) = decode_amr_nb(&encoded)?;
    assert_eq!(codec, AudioCodec::AmrNb);
    assert_eq!(rate, AMR_NB_RATE);
    assert_eq!(channels, 1);
    assert_eq!(decoded.len(), frames.len() * AMR_NB_FRAME_SAMPLES);
    assert!(decoded.iter().all(|sample| sample.is_finite()));
    assert_eq!(probe(&encoded)?.duration_ms, 520);
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_storage_decode_preserves_reference_dtx_and_comfort_noise() -> Result<()> {
    let encoded = include_bytes!("../../tests/fixtures/amr/amrnb_dtx_mode0.amr");
    let expected = include_bytes!("../../tests/fixtures/amr/amrnb_dtx_mode0_reference.pcm");
    let (variant, frames) = storage::read(encoded).map_err(codec_error_from)?;
    assert_eq!(variant, AmrVariant::NarrowBand);
    let mut frame_kinds = [0usize; 3];
    for frame in &frames {
        match frame.frame_type {
            AmrFrameType::Speech(_) => frame_kinds[0] += 1,
            AmrFrameType::Sid(AmrVariant::NarrowBand) => frame_kinds[1] += 1,
            AmrFrameType::NoData => frame_kinds[2] += 1,
            other => return Err(codec_error(format!("unexpected AMR-NB frame {other:?}"))),
        }
    }
    assert_eq!(frame_kinds, [75, 12, 63]);

    let (codec, decoded, rate, channels) = decode_amr_nb(encoded)?;
    assert_eq!(codec, AudioCodec::AmrNb);
    assert_eq!(rate, AMR_NB_RATE);
    assert_eq!(channels, 1);
    assert_eq!(probe(encoded)?.duration_ms, 3_000);
    assert_eq!(expected.len(), decoded.len() * 2);
    let (reference_samples, reference_remainder) = expected.as_chunks::<2>();
    assert_eq!(reference_remainder, &[] as &[u8]);
    for (actual, reference) in decoded.iter().zip(reference_samples) {
        let pcm = i16::from_le_bytes([reference[0], reference[1]]);
        assert_eq!(actual.to_bits(), (f32::from(pcm) / 32_768.0).to_bits());
    }

    let peaks = waveform(encoded, 16)?;
    assert!(peaks.iter().any(|peak| *peak > 0));
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_encoding_matches_pinned_3gpp_mode_seven_storage() -> Result<()> {
    let source = include_bytes!("../../tests/fixtures/amr/amrnb_encoder_input.pcm");
    let expected = include_bytes!("../../tests/fixtures/amr/amrnb_encoder_mode7_reference.amr");
    let (source_samples, source_remainder) = source.as_chunks::<2>();
    assert_eq!(source_remainder, &[] as &[u8]);
    let samples: Vec<i16> = source_samples
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect();
    let wav = audio::pcm16_to_wav(&samples, AMR_NB_RATE, 1)?;
    let encoded = transcode(&wav, AudioCodec::WavPcm16, AudioCodec::AmrNb)?;
    assert_eq!(encoded, expected);
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_transcode_resamples_and_downmixes_to_the_platform_rate() -> Result<()> {
    let stereo: Vec<i16> = (0usize..48_000)
        .flat_map(|index| {
            let sample = if (index / 24).is_multiple_of(2) {
                10_000
            } else {
                -10_000
            };
            [sample, sample]
        })
        .collect();
    let wav = audio::pcm16_to_wav(&stereo, 48_000, 2)?;
    let amr = transcode(&wav, AudioCodec::WavPcm16, AudioCodec::AmrNb)?;
    let info = probe(&amr)?;
    assert_eq!(info.codec, AudioCodec::AmrNb);
    assert_eq!(info.sample_rate, AMR_NB_RATE);
    assert_eq!(info.channels, 1);
    assert_eq!(info.duration_ms, 1_000);
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_storage_rejects_truncated_reserved_and_over_duration_frames() {
    let mut truncated = b"#!AMR\n".to_vec();
    truncated.push(0x04);
    assert!(probe(&truncated).is_err());

    let mut reserved = b"#!AMR\n".to_vec();
    reserved.push(9 << 3);
    assert!(probe(&reserved).is_err());

    let mut over_duration = b"#!AMR\n".to_vec();
    over_duration.extend(std::iter::repeat_n(15 << 3 | 0x04, MAX_AMR_NB_FRAMES + 1));
    assert!(probe(&over_duration).is_err());
}

fn stereo_aac_fixture() -> Result<Vec<u8>> {
    let (bytes, duration_samples) = stereo_aac_muxed_fixture()?;
    repair_m4a(bytes, duration_samples)
}

fn stereo_aac_muxed_fixture() -> Result<(Vec<u8>, usize)> {
    use bytes::Bytes;
    use mp4::{
        AacConfig, AudioObjectType, ChannelConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample,
        Mp4Writer, SampleFreqIndex, TrackConfig, TrackType,
    };
    use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};

    let pcm: Vec<i16> = (0..9_600).flat_map(|_| [6_000, 6_000]).collect();
    let mut encoder = StreamEncoder::new(EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        bitrate: 128_000,
    })
    .map_err(codec_error_from)?;
    let adts = encoder.encode_all(&pcm).map_err(codec_error_from)?;
    let frames = aac_frames(&adts)?;
    let track = TrackConfig {
        track_type: TrackType::Audio,
        timescale: VOICE_RATE,
        language: "und".into(),
        media_conf: MediaConfig::AacConfig(AacConfig {
            bitrate: 128_000,
            profile: AudioObjectType::AacLowComplexity,
            freq_index: SampleFreqIndex::Freq48000,
            chan_conf: ChannelConfig::Stereo,
        }),
    };
    let config = Mp4Config {
        major_brand: FourCC::from(*b"M4A "),
        minor_version: 0,
        compatible_brands: vec![FourCC::from(*b"M4A "), FourCC::from(*b"isom")],
        timescale: VOICE_RATE,
    };
    let mut writer =
        Mp4Writer::write_start(Cursor::new(Vec::new()), &config).map_err(codec_error_from)?;
    writer.add_track(&track).map_err(codec_error_from)?;
    let mut start_time = 0u64;
    for frame in frames.iter().skip(1) {
        writer
            .write_sample(
                1,
                &Mp4Sample {
                    start_time,
                    duration: 1024,
                    rendering_offset: 0,
                    is_sync: true,
                    bytes: Bytes::copy_from_slice(frame),
                },
            )
            .map_err(codec_error_from)?;
        start_time += 1024;
    }
    writer.write_end().map_err(codec_error_from)?;
    Ok((writer.into_writer().into_inner(), 9_600))
}

fn five_minute_silent_aac_fixture(duration_samples: usize) -> Result<Vec<u8>> {
    use bytes::Bytes;
    use mp4::{
        AacConfig, AudioObjectType, ChannelConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample,
        Mp4Writer, SampleFreqIndex, TrackConfig, TrackType,
    };
    use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};

    let mut encoder = StreamEncoder::new(EncoderConfig {
        sample_rate: 48_000,
        channels: 1,
        bitrate: 64_000,
    })
    .map_err(codec_error_from)?;
    let adts = encoder
        .encode_all(&vec![0; AAC_FRAME_SAMPLES * 2])
        .map_err(codec_error_from)?;
    let frame = *aac_frames(&adts)?
        .get(1)
        .ok_or_else(|| codec_error("test AAC encoder returned too few frames"))?;
    let track = TrackConfig {
        track_type: TrackType::Audio,
        timescale: VOICE_RATE,
        language: "und".into(),
        media_conf: MediaConfig::AacConfig(AacConfig {
            bitrate: 64_000,
            profile: AudioObjectType::AacLowComplexity,
            freq_index: SampleFreqIndex::Freq48000,
            chan_conf: ChannelConfig::Mono,
        }),
    };
    let config = Mp4Config {
        major_brand: FourCC::from(*b"M4A "),
        minor_version: 0,
        compatible_brands: vec![FourCC::from(*b"M4A "), FourCC::from(*b"isom")],
        timescale: VOICE_RATE,
    };
    let mut writer =
        Mp4Writer::write_start(Cursor::new(Vec::new()), &config).map_err(codec_error_from)?;
    writer.add_track(&track).map_err(codec_error_from)?;
    let full_frames = duration_samples / AAC_FRAME_SAMPLES;
    let final_duration = duration_samples % AAC_FRAME_SAMPLES;
    let sample_count = full_frames + usize::from(final_duration > 0);
    for index in 0..sample_count {
        let start_time = u64::try_from(index * AAC_FRAME_SAMPLES).map_err(codec_error_from)?;
        let duration = if index == full_frames && final_duration > 0 {
            final_duration
        } else {
            AAC_FRAME_SAMPLES
        };
        writer
            .write_sample(
                1,
                &Mp4Sample {
                    start_time,
                    duration: u32::try_from(duration).map_err(codec_error_from)?,
                    rendering_offset: 0,
                    is_sync: true,
                    bytes: Bytes::copy_from_slice(frame),
                },
            )
            .map_err(codec_error_from)?;
    }
    writer.write_end().map_err(codec_error_from)?;
    repair_m4a(writer.into_writer().into_inner(), duration_samples)
}

fn multi_track_aac_fixture() -> Result<Vec<u8>> {
    use bytes::Bytes;
    use mp4::{
        AacConfig, AudioObjectType, ChannelConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample,
        Mp4Writer, SampleFreqIndex, TrackConfig, TrackType,
    };
    use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};

    let mut encoder = StreamEncoder::new(EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        bitrate: 128_000,
    })
    .map_err(codec_error_from)?;
    let adts = encoder
        .encode_all(&vec![4_000; AAC_FRAME_SAMPLES * 12 * 2])
        .map_err(codec_error_from)?;
    let frames = aac_frames(&adts)?;
    let track = TrackConfig {
        track_type: TrackType::Audio,
        timescale: VOICE_RATE,
        language: "und".into(),
        media_conf: MediaConfig::AacConfig(AacConfig {
            bitrate: 128_000,
            profile: AudioObjectType::AacLowComplexity,
            freq_index: SampleFreqIndex::Freq48000,
            chan_conf: ChannelConfig::Stereo,
        }),
    };
    let config = Mp4Config {
        major_brand: FourCC::from(*b"M4A "),
        minor_version: 0,
        compatible_brands: vec![FourCC::from(*b"M4A "), FourCC::from(*b"isom")],
        timescale: VOICE_RATE,
    };
    let mut writer =
        Mp4Writer::write_start(Cursor::new(Vec::new()), &config).map_err(codec_error_from)?;
    writer.add_track(&track).map_err(codec_error_from)?;
    writer.add_track(&track).map_err(codec_error_from)?;
    for (track_id, frame_count) in [(1, 4), (2, 9)] {
        let mut start_time = 0u64;
        for frame in frames.iter().skip(1).take(frame_count) {
            writer
                .write_sample(
                    track_id,
                    &Mp4Sample {
                        start_time,
                        duration: u32::try_from(AAC_FRAME_SAMPLES).map_err(codec_error_from)?,
                        rendering_offset: 0,
                        is_sync: true,
                        bytes: Bytes::copy_from_slice(frame),
                    },
                )
                .map_err(codec_error_from)?;
            start_time += AAC_FRAME_SAMPLES as u64;
        }
    }
    writer.write_end().map_err(codec_error_from)?;
    let mut bytes = writer.into_writer().into_inner();
    repair_test_sl_config_descriptors(&mut bytes)?;
    Ok(bytes)
}

fn repair_test_sl_config_descriptors(bytes: &mut [u8]) -> Result<()> {
    let esds_types: Vec<usize> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(index, bytes)| (bytes == b"esds").then_some(index))
        .collect();
    for esds_type in esds_types {
        let atom_start = esds_type
            .checked_sub(4)
            .ok_or_else(|| codec_error("invalid test esds atom"))?;
        let atom_size = read_be_u32(bytes, atom_start)? as usize;
        let atom_end = atom_start
            .checked_add(atom_size)
            .ok_or_else(|| codec_error("test esds size overflow"))?;
        let descriptor_start = esds_type + 8;
        let descriptors = bytes
            .get(descriptor_start..atom_end)
            .ok_or_else(|| codec_error("truncated test esds"))?;
        let sl_config = descriptors
            .windows(2)
            .position(|window| window == [0x06, 0x00])
            .ok_or_else(|| codec_error("missing test SLConfig descriptor"))?;
        bytes[descriptor_start + sl_config + 1] = 1;
        bytes[descriptor_start + sl_config + 2] = 2;
    }
    Ok(())
}

fn aac_frames(adts: &[u8]) -> Result<Vec<&[u8]>> {
    let mut frames = Vec::new();
    let mut position = 0;
    while position < adts.len() {
        if adts.len() - position < 7 || adts[position] != 0xff {
            return Err(codec_error("invalid test AAC framing"));
        }
        let header = if adts[position + 1] & 1 == 0 { 9 } else { 7 };
        let length = (usize::from(adts[position + 3] & 3) << 11)
            | (usize::from(adts[position + 4]) << 3)
            | usize::from(adts[position + 5] >> 5);
        if length < header || position + length > adts.len() {
            return Err(codec_error("truncated test AAC frame"));
        }
        frames.push(&adts[position + header..position + length]);
        position += length;
    }
    Ok(frames)
}

fn codec_message<T>(result: Result<T>) -> Option<String> {
    match result {
        Err(Error::AudioCodec(message)) => Some(message),
        _ => None,
    }
}

/// An `esds` atom whose descriptors hold `descriptors`, sized to fit them.
fn esds_atom(descriptors: &[u8]) -> Vec<u8> {
    let size = u32::try_from(12 + descriptors.len()).unwrap_or(u32::MAX);
    let mut atom = size.to_be_bytes().to_vec();
    atom.extend_from_slice(b"esds");
    atom.extend_from_slice(&[0, 0, 0, 0]);
    atom.extend_from_slice(descriptors);
    atom
}

fn sized(kind: [u8; 4]) -> Vec<u8> {
    let mut atom = 8u32.to_be_bytes().to_vec();
    atom.extend_from_slice(&kind);
    atom
}

/// Muxer output reduced to the atoms `repair_m4a` reads, in muxer order.
fn repairable_m4a(track_headers: &[u8]) -> Vec<u8> {
    let mut bytes = sized(*b"moov");
    bytes.extend(sized(*b"trak"));
    bytes.extend(esds_atom(&[0x06, 0x00, 0x00]));
    bytes.extend_from_slice(track_headers);
    bytes.extend(sized(*b"mdia"));
    bytes
}

#[test]
fn m4a_repair_rejects_each_malformed_decoder_configuration() {
    assert_eq!(
        codec_message(repair_m4a(b"esds".to_vec(), 1)).as_deref(),
        Some("invalid M4A AAC decoder configuration")
    );
    let mut oversized = esds_atom(&[0x06, 0x00, 0x00]);
    oversized[..4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        codec_message(repair_m4a(oversized, 1)).as_deref(),
        Some("truncated M4A AAC descriptors")
    );
    assert_eq!(
        codec_message(repair_m4a(esds_atom(&[0x05, 0x00, 0x00]), 1)).as_deref(),
        Some("M4A AAC decoder configuration has no SLConfig descriptor")
    );
}

#[test]
fn m4a_repair_rejects_missing_or_misplaced_track_atoms() {
    let mut no_track = esds_atom(&[0x06, 0x00, 0x00]);
    no_track.extend(sized(*b"mdia"));
    no_track.extend(sized(*b"moov"));
    assert_eq!(
        codec_message(repair_m4a(no_track, 1)).as_deref(),
        Some("M4A track atom is missing")
    );

    let mut track_first = b"trak".to_vec();
    track_first.extend(esds_atom(&[0x06, 0x00, 0x00]));
    track_first.extend(sized(*b"mdia"));
    track_first.extend(sized(*b"moov"));
    assert_eq!(
        codec_message(repair_m4a(track_first, 1)).as_deref(),
        Some("invalid M4A atom position")
    );

    let mut full_track = sized(*b"moov");
    full_track.extend_from_slice(&u32::MAX.to_be_bytes());
    full_track.extend_from_slice(b"trak");
    full_track.extend(esds_atom(&[0x06, 0x00, 0x00]));
    full_track.extend(sized(*b"mdia"));
    assert_eq!(
        codec_message(repair_m4a(full_track, 1)).as_deref(),
        Some("M4A atom is too large")
    );
}

#[test]
fn m4a_repair_rejects_missing_or_truncated_duration_headers() {
    assert_eq!(
        codec_message(repair_m4a(repairable_m4a(&[]), 1)).as_deref(),
        Some("M4A track header is missing")
    );
    assert_eq!(
        codec_message(repair_m4a(repairable_m4a(b"tkhd"), 1)).as_deref(),
        Some("truncated M4A track header")
    );

    let mut track_header = b"tkhd".to_vec();
    track_header.extend_from_slice(&[0; 24]);
    assert_eq!(
        codec_message(repair_m4a(repairable_m4a(&track_header), 1)).as_deref(),
        Some("M4A movie header is missing")
    );
    track_header.extend_from_slice(b"mvhd");
    assert_eq!(
        codec_message(repair_m4a(repairable_m4a(&track_header), 1)).as_deref(),
        Some("truncated M4A movie header")
    );
}

#[test]
fn big_endian_reads_reject_truncated_and_overflowing_offsets() {
    assert_eq!(
        codec_message(read_be_u32(&[1, 2], 0)).as_deref(),
        Some("truncated M4A atom")
    );
    assert_eq!(
        codec_message(read_be_u32(&[], usize::MAX)).as_deref(),
        Some("M4A atom offset overflow")
    );
}

#[test]
fn symphonia_rejects_the_dedicated_amr_codec() -> Result<()> {
    let wav = audio::f32_mono_to_wav(&[0.2; 960], VOICE_RATE)?;
    assert_eq!(
        codec_message(decode_symphonia(&wav, AudioCodec::AmrNb, "wav")).as_deref(),
        Some("AMR-NB uses its dedicated decoder")
    );
    Ok(())
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_encoding_rejects_empty_and_over_duration_audio() {
    assert_eq!(
        codec_message(encode_amr_nb(&[])).as_deref(),
        Some("audio contains no samples")
    );
    let over_duration = vec![0.0; (MAX_AMR_NB_FRAMES + 1) * AMR_NB_FRAME_SAMPLES];
    assert_eq!(
        codec_message(encode_amr_nb(&over_duration)).as_deref(),
        Some("AMR-NB audio exceeds the five minute limit")
    );
}

#[test]
#[cfg(feature = "amr-nb")]
fn amr_nb_decoding_rejects_wideband_and_empty_storage() {
    assert_eq!(
        codec_message(decode_amr_nb(b"#!AMR-WB\n")).as_deref(),
        Some("AMR-WB storage is not supported")
    );
    assert_eq!(
        codec_message(decode_amr_nb(b"#!AMR\n")).as_deref(),
        Some("AMR-NB file contains no audio frames")
    );
}

#[test]
fn ogg_opus_with_more_than_two_channels_is_rejected() -> Result<()> {
    let head = OpusHead {
        channel_count: 3,
        pre_skip: 0,
        input_sample_rate: VOICE_RATE,
        output_gain_q8: 0,
        mapping_family: 1,
        stream_count: 2,
        coupled_count: 1,
        channel_mapping: vec![0, 1, 2],
    };
    let bytes = OggOpusWriter::new(Vec::new(), head)
        .map_err(codec_error_from)?
        .finish()
        .map_err(codec_error_from)?;
    assert_eq!(
        codec_message(decode_opus(&bytes)).as_deref(),
        Some("voice Opus supports one or two channels")
    );
    Ok(())
}

#[test]
fn m4a_with_a_zero_length_edit_has_no_playable_audio() -> Result<()> {
    let (raw_m4a, _) = stereo_aac_muxed_fixture()?;
    let silent_edit = repair_m4a(raw_m4a, 0)?;
    assert_eq!(
        codec_message(decode_symphonia(&silent_edit, AudioCodec::M4aAac, "m4a")).as_deref(),
        Some("M4A audio duration is empty")
    );
    Ok(())
}

#[test]
fn m4a_with_corrupt_aac_frames_fails_to_decode() -> Result<()> {
    let mut m4a = stereo_aac_fixture()?;
    let media_type = find_last(&m4a, b"mdat").ok_or_else(|| codec_error("missing mdat"))?;
    let media_end = media_type - 4 + read_be_u32(&m4a, media_type - 4)? as usize;
    // Every frame now opens with a single-channel element whose ICS reserved
    // bit is set, which no AAC decoder accepts.
    m4a[media_type + 4..media_end].fill(0x1f);
    let message = codec_message(decode_symphonia(&m4a, AudioCodec::M4aAac, "m4a"));
    assert!(
        message
            .as_deref()
            .is_some_and(|message| message.starts_with("audio packet decode failed")),
        "{message:?}"
    );
    Ok(())
}

#[test]
fn m4a_duration_needs_the_decoded_track_in_the_container() -> Result<()> {
    let m4a = stereo_aac_fixture()?;
    let mp4 = mp4::Mp4Reader::read_header(Cursor::new(m4a.clone()), m4a.len() as u64)
        .map_err(codec_error_from)?;
    assert_eq!(
        codec_message(m4a_playable_samples(&mp4, u32::MAX, VOICE_RATE, 1)).as_deref(),
        Some("decoded M4A audio track metadata is missing")
    );
    Ok(())
}
