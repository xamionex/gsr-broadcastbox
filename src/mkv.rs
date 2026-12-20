//! A minimal live Matroska writer with one track per stream.
//!
//! Matroska stores the size of every frame, so a player can show a frame as soon as it is complete.

const EBML: &[u8] = &[0x1a, 0x45, 0xdf, 0xa3];
const SEGMENT: &[u8] = &[0x18, 0x53, 0x80, 0x67];
const INFO: &[u8] = &[0x15, 0x49, 0xa9, 0x66];
const TRACKS: &[u8] = &[0x16, 0x54, 0xae, 0x6b];
const CLUSTER: &[u8] = &[0x1f, 0x43, 0xb6, 0x75];
/// A live stream has no known size.
const UNKNOWN_SIZE: &[u8] = &[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

const VIDEO_TRACK: u8 = 1;
const AUDIO_TRACK: u8 = 2;

/// The start of a video stream. Parameter sets stay inside the frames.
pub fn video_header(codec_id: &str) -> Vec<u8> {
    header(VIDEO_TRACK, codec_id, &[])
}

/// The start of a 48 kHz stereo Opus stream.
pub fn opus_header() -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    // Version 1, two channels, no pre-skip, 48000 Hz, no gain, default channel mapping.
    head.extend([1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    let audio = [
        element(&[0xb5], &48_000f64.to_be_bytes()),
        element(&[0x9f], &[2]),
    ]
    .concat();
    let extra = [element(&[0x63, 0xa2], &head), element(&[0xe1], &audio)].concat();
    header(AUDIO_TRACK, "A_OPUS", &extra)
}

/// One frame in a cluster of its own, so nothing has to wait for the next frame.
pub fn frame(time_ms: u64, keyframe: bool, data: &[u8]) -> Vec<u8> {
    let time = element(&[0xe7], &time_ms.to_be_bytes());
    // Track 1, no offset from the cluster time, then the keyframe flag.
    let prefix = [0x81, 0, 0, if keyframe { 0x80 } else { 0 }];
    let block_size = prefix.len() + data.len();

    let mut out = Vec::with_capacity(data.len() + 48);
    out.extend(CLUSTER);
    out.extend(size(time.len() + 1 + 8 + block_size));
    out.extend(time);
    out.push(0xa3);
    out.extend(size(block_size));
    out.extend(prefix);
    out.extend(data);
    out
}

fn header(track_type: u8, codec_id: &str, extra: &[u8]) -> Vec<u8> {
    let ebml = [
        element(&[0x42, 0x82], b"matroska"),
        element(&[0x42, 0x87], &[4]),
        element(&[0x42, 0x85], &[2]),
    ]
    .concat();
    let info = [
        // Timestamps count milliseconds.
        element(&[0x2a, 0xd7, 0xb1], &1_000_000u32.to_be_bytes()),
        element(&[0x4d, 0x80], b"gsr-broadcastbox"),
        element(&[0x57, 0x41], b"gsr-broadcastbox"),
    ]
    .concat();
    let track = [
        element(&[0xd7], &[1]),
        element(&[0x73, 0xc5], &[1]),
        element(&[0x83], &[track_type]),
        element(&[0x9c], &[0]),
        element(&[0x86], codec_id.as_bytes()),
        extra.to_vec(),
    ]
    .concat();
    [
        element(EBML, &ebml),
        SEGMENT.to_vec(),
        UNKNOWN_SIZE.to_vec(),
        element(INFO, &info),
        element(TRACKS, &element(&[0xae], &track)),
    ]
    .concat()
}

fn element(id: &[u8], data: &[u8]) -> Vec<u8> {
    [id, size(data.len()).as_slice(), data].concat()
}

/// Sizes always use the eight byte form, which avoids a variable length encoder.
fn size(length: usize) -> [u8; 8] {
    ((1u64 << 56) | length as u64).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Split a buffer into elements with IDs of the given length.
    fn parse(mut data: &[u8], id_length: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut found = Vec::new();
        while !data.is_empty() {
            let (id, rest) = data.split_at(id_length);
            let (length, rest) = rest.split_first_chunk::<8>().unwrap();
            let length = u64::from_be_bytes(*length) & !(1 << 56);
            let (content, rest) = rest.split_at(length as usize);
            found.push((id.to_vec(), content.to_vec()));
            data = rest;
        }
        found
    }

    #[test]
    fn a_frame_is_one_complete_cluster() {
        let written = frame(70_000, true, b"abc");
        let clusters = parse(&written, 4);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].0, CLUSTER);
        let children = parse(&clusters[0].1, 1);
        assert_eq!(children[0], (vec![0xe7], 70_000u64.to_be_bytes().to_vec()));
        assert_eq!(children[1], (vec![0xa3], b"\x81\0\0\x80abc".to_vec()));

        let delta = frame(0, false, b"abc");
        assert!(delta.ends_with(b"\x81\0\0\0abc"));
    }

    #[test]
    fn headers_name_the_codec() {
        let has = |data: &[u8], text: &[u8]| data.windows(text.len()).any(|part| part == text);
        assert!(has(&video_header("V_VP9"), b"V_VP9"));
        assert!(has(&opus_header(), b"A_OPUS"));
        assert!(has(&opus_header(), b"OpusHead\x01\x02"));
    }
}
