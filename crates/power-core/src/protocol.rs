//! Framed serial protocol for the Gateway 2 ↔ Gateway 1 link.
//!
//! Wire frame (before COBS): `version(1) | kind(1) | flags(1) | seq(2 LE) |
//! ack(2 LE) | len(2 LE) | payload(len) | crc32(4 LE)`, where CRC32 covers
//! everything before the CRC. The frame is COBS-encoded and terminated by one
//! `0x00` delimiter. This mirrors `firmware/shared/protocol.hpp`.

use std::collections::VecDeque;

pub const FRAME_VERSION: u8 = 2;
pub const MAX_PAYLOAD: usize = 4096;
pub const MAX_ENCODED_FRAME: usize = MAX_PAYLOAD + 32;
pub const FLAG_ACK_REQUIRED: u8 = 0x01;
pub const FLAG_RETRANSMIT: u8 = 0x02;
pub const FLAG_PRIORITY: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    Hello = 1,
    TelemetryJson = 2,
    Alert = 3,
    Status = 4,
    Config = 5,
    ConfigAck = 6,
    OtaBegin = 7,
    OtaChunk = 8,
    OtaAck = 9,
    OtaEnd = 10,
    OtaResult = 11,
    Heartbeat = 12,
    Event = 13,
}

impl FrameKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Hello,
            2 => Self::TelemetryJson,
            3 => Self::Alert,
            4 => Self::Status,
            5 => Self::Config,
            6 => Self::ConfigAck,
            7 => Self::OtaBegin,
            8 => Self::OtaChunk,
            9 => Self::OtaAck,
            10 => Self::OtaEnd,
            11 => Self::OtaResult,
            12 => Self::Heartbeat,
            13 => Self::Event,
            _ => return None,
        })
    }

    /// Lower number = more important. Alerts always win.
    pub fn priority(self) -> u8 {
        match self {
            FrameKind::Alert => 0,
            FrameKind::TelemetryJson | FrameKind::OtaResult | FrameKind::ConfigAck => 1,
            FrameKind::OtaAck | FrameKind::Heartbeat | FrameKind::Hello | FrameKind::Event => 2,
            FrameKind::Status | FrameKind::Config => 3,
            FrameKind::OtaBegin | FrameKind::OtaChunk | FrameKind::OtaEnd => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub version: u8,
    pub kind: FrameKind,
    pub flags: u8,
    pub seq: u16,
    pub ack: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(kind: FrameKind, seq: u16, payload: Vec<u8>) -> Self {
        Self {
            version: FRAME_VERSION,
            kind,
            flags: 0,
            seq,
            ack: 0,
            payload,
        }
    }

    pub fn requires_ack(mut self) -> Self {
        self.flags |= FLAG_ACK_REQUIRED;
        self
    }

    pub fn with_priority(mut self) -> Self {
        self.flags |= FLAG_PRIORITY;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    TooShort,
    BadVersion(u8),
    UnknownKind(u8),
    PayloadTooLarge(usize),
    BadCobs,
    BadLength,
    BadCrc { expected: u32, actual: u32 },
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub fn cobs_encode(input: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8];
    let mut code_idx = 0usize;
    let mut code = 1u8;
    for &b in input {
        if b == 0 {
            out[code_idx] = code;
            code = 1;
            code_idx = out.len();
            out.push(0);
        } else {
            out.push(b);
            code += 1;
            if code == 0xFF {
                out[code_idx] = 0xFF;
                code = 1;
                code_idx = out.len();
                out.push(0);
            }
        }
    }
    out[code_idx] = code;
    out
}

pub fn cobs_decode(input: &[u8]) -> Result<Vec<u8>, FrameError> {
    if input.is_empty() || input.len() > MAX_ENCODED_FRAME {
        return Err(FrameError::BadCobs);
    }
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let code = input[i] as usize;
        if code == 0 {
            return Err(FrameError::BadCobs);
        }
        i += 1;
        let n = code - 1;
        if i + n > input.len() {
            return Err(FrameError::BadCobs);
        }
        out.extend_from_slice(&input[i..i + n]);
        i += n;
        if code < 0xFF && i < input.len() {
            out.push(0);
        }
    }
    Ok(out)
}

/// Encode a frame including its trailing `0x00` wire delimiter.
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, FrameError> {
    if frame.version != FRAME_VERSION {
        return Err(FrameError::BadVersion(frame.version));
    }
    if frame.payload.len() > MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge(frame.payload.len()));
    }
    let mut raw = Vec::with_capacity(9 + frame.payload.len() + 4);
    raw.push(frame.version);
    raw.push(frame.kind as u8);
    raw.push(frame.flags);
    raw.extend_from_slice(&frame.seq.to_le_bytes());
    raw.extend_from_slice(&frame.ack.to_le_bytes());
    raw.extend_from_slice(&(frame.payload.len() as u16).to_le_bytes());
    raw.extend_from_slice(&frame.payload);
    let crc = crc32(&raw);
    raw.extend_from_slice(&crc.to_le_bytes());
    let mut wire = cobs_encode(&raw);
    wire.push(0);
    Ok(wire)
}

/// Decode one wire frame. A single trailing delimiter is accepted and ignored.
pub fn decode_frame(wire: &[u8]) -> Result<Frame, FrameError> {
    let compact = if wire.last() == Some(&0) {
        &wire[..wire.len() - 1]
    } else {
        wire
    };
    if compact.is_empty() {
        return Err(FrameError::TooShort);
    }
    let raw = cobs_decode(compact)?;
    if raw.len() < 9 + 4 {
        return Err(FrameError::TooShort);
    }
    if raw[0] != FRAME_VERSION {
        return Err(FrameError::BadVersion(raw[0]));
    }
    let kind = FrameKind::from_u8(raw[1]).ok_or(FrameError::UnknownKind(raw[1]))?;
    let flags = raw[2];
    let seq = u16::from_le_bytes([raw[3], raw[4]]);
    let ack = u16::from_le_bytes([raw[5], raw[6]]);
    let plen = u16::from_le_bytes([raw[7], raw[8]]) as usize;
    if plen > MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge(plen));
    }
    if raw.len() != 9 + plen + 4 {
        return Err(FrameError::BadLength);
    }
    let body_end = 9 + plen;
    let expected = u32::from_le_bytes([
        raw[body_end],
        raw[body_end + 1],
        raw[body_end + 2],
        raw[body_end + 3],
    ]);
    let actual = crc32(&raw[..body_end]);
    if actual != expected {
        return Err(FrameError::BadCrc { expected, actual });
    }
    Ok(Frame {
        version: FRAME_VERSION,
        kind,
        flags,
        seq,
        ack,
        payload: raw[9..body_end].to_vec(),
    })
}

/// Incremental stream decoder for UART bytes. Garbage or corrupt frames are
/// skipped and counted; a delimiter always resynchronizes the stream.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    buf: Vec<u8>,
    pub corrupt_frames: u64,
    pub oversized_frames: u64,
}

impl StreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        for &b in bytes {
            if b == 0 {
                if self.buf.is_empty() {
                    continue;
                }
                match decode_frame(&self.buf) {
                    Ok(frame) => frames.push(frame),
                    Err(_) => self.corrupt_frames += 1,
                }
                self.buf.clear();
            } else if self.buf.len() >= MAX_ENCODED_FRAME {
                self.oversized_frames += 1;
                self.buf.clear();
            } else {
                self.buf.push(b);
            }
        }
        frames
    }

    pub fn pending_bytes(&self) -> usize {
        self.buf.len()
    }
}

/// Split an artifact into OTA chunks of at most `chunk_size` bytes.
pub fn ota_chunks(image: &[u8], chunk_size: usize) -> Vec<&[u8]> {
    let n = chunk_size.clamp(1, 512);
    image.chunks(n).collect()
}

/// Bounded priority queue used by the gateway relay. Highest priority
/// (lowest number) first, FIFO within the same priority.
#[derive(Debug, Default)]
pub struct PriorityQueue<T> {
    lanes: [VecDeque<T>; 5],
    len: usize,
    capacity: usize,
}

impl<T> PriorityQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            lanes: Default::default(),
            len: 0,
            capacity,
        }
    }

    pub fn push(&mut self, priority: u8, item: T) -> Result<(), T> {
        if self.len >= self.capacity {
            return Err(item);
        }
        self.lanes[(priority as usize).min(self.lanes.len() - 1)].push_back(item);
        self.len += 1;
        Ok(())
    }

    pub fn pop(&mut self) -> Option<T> {
        for lane in &mut self.lanes {
            if let Some(item) = lane.pop_front() {
                self.len -= 1;
                return Some(item);
            }
        }
        None
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cobs_roundtrip_with_zeros_and_long_runs() {
        for input in [
            &b""[..],
            &b"a"[..],
            &b"\x00"[..],
            &b"\x00\x00\x01\x00"[..],
            &[0xAA; 254][..],
            &[0xBB; 255][..],
            &[0xCC; 1000][..],
            &[0u8, 1, 2, 0, 3, 0, 0][..],
        ] {
            let enc = cobs_encode(input);
            assert!(enc.iter().all(|b| *b != 0));
            assert_eq!(cobs_decode(&enc).unwrap(), input);
        }
    }

    #[test]
    fn frame_roundtrip() {
        let frame = Frame::new(
            FrameKind::OtaChunk,
            42,
            (0..=255u8).cycle().take(512).collect(),
        )
        .requires_ack()
        .with_priority();
        let wire = encode_frame(&frame).unwrap();
        assert_eq!(wire.last(), Some(&0));
        assert!(wire[..wire.len() - 1].iter().all(|b| *b != 0));
        let back = decode_frame(&wire).unwrap();
        assert_eq!(back, frame);
        assert_eq!(back.flags, FLAG_ACK_REQUIRED | FLAG_PRIORITY);
    }

    #[test]
    fn rejects_corruption_truncation_and_bad_crc() {
        let frame = Frame::new(FrameKind::Config, 7, b"{\"x\":1}".to_vec());
        let wire = encode_frame(&frame).unwrap();
        let mut corrupt = wire.clone();
        corrupt[3] ^= 0x55;
        assert!(matches!(
            decode_frame(&corrupt),
            Err(FrameError::BadCrc { .. }) | Err(FrameError::BadCobs)
        ));
        assert!(decode_frame(&wire[..3]).is_err());
        let mut bad_ver = frame.clone();
        bad_ver.version = 1;
        assert_eq!(encode_frame(&bad_ver), Err(FrameError::BadVersion(1)));

        let mut huge = Frame::new(FrameKind::OtaChunk, 1, vec![1; MAX_PAYLOAD + 1]);
        assert_eq!(
            encode_frame(&huge),
            Err(FrameError::PayloadTooLarge(MAX_PAYLOAD + 1))
        );
        huge.payload.clear();
    }

    #[test]
    fn stream_decoder_resyncs_after_garbage_and_corruption() {
        let mut dec = StreamDecoder::new();
        let a = encode_frame(&Frame::new(FrameKind::Alert, 1, b"off".to_vec())).unwrap();
        let b = encode_frame(&Frame::new(FrameKind::TelemetryJson, 2, b"{}".to_vec())).unwrap();
        let mut stream = Vec::new();
        stream.extend_from_slice(b"garbage");
        stream.push(0);
        stream.extend_from_slice(&a);
        let mut bad = b.clone();
        bad[2] ^= 0xFF;
        stream.extend_from_slice(&bad);
        stream.extend_from_slice(&b);
        stream.extend_from_slice(&b[..b.len() - 1]); // partial frame, no delimiter yet
        let frames = dec.feed(&stream);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].kind, FrameKind::Alert);
        assert_eq!(
            frames[1],
            Frame::new(FrameKind::TelemetryJson, 2, b"{}".to_vec())
        );
        // One rejected "garbage" chunk plus one corrupted frame.
        assert_eq!(dec.corrupt_frames, 2);
        assert_eq!(dec.pending_bytes(), b.len() - 1);
        let rest = dec.feed(&[0]);
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn priority_queue_serves_alerts_before_ota() {
        let mut q = PriorityQueue::new(3);
        assert!(q.push(4, "ota1").is_ok());
        assert!(q.push(1, "telemetry").is_ok());
        assert!(q.push(0, "alert").is_ok());
        assert_eq!(q.push(0, "overflow"), Err("overflow"));
        assert_eq!(q.pop(), Some("alert"));
        assert_eq!(q.pop(), Some("telemetry"));
        assert_eq!(q.pop(), Some("ota1"));
        assert!(q.is_empty());
    }

    #[test]
    fn chunks_respect_limit() {
        let image = vec![0u8; 1000];
        let chunks = ota_chunks(&image, 256);
        assert_eq!(chunks.len(), 4);
        assert!(chunks.iter().all(|c| c.len() <= 256));
        assert_eq!(chunks.iter().map(|c| c.len()).sum::<usize>(), 1000);
    }
}
