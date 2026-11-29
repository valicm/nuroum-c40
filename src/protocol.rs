//! The C40's vendor control protocol, carried in HID reports.
//!
//! Frame layout, all fields big-endian:
//!
//! ```text
//! 0      2      4      6      8      10     12     14
//! | FFA5 | 0001 | dst  | src  | cmd  | len  | crc  | payload (len bytes) ...
//!  magic   ver                                       crc = CRC-16/XMODEM over the
//!                                                    whole frame with crc field = 0
//! ```
//!
//! Replies carry `cmd + 0x80`; their value is the payload read as a 1/2/4-byte BE integer.

pub const MAGIC: u16 = 0xFFA5;
pub const VERSION: u16 = 0x0001;
pub const HOST: u16 = 0x0001;
/// Video/ISP side of the camera.
pub const DST_VIDEO: u16 = 0x0002;
/// Audio DSP (audio-algorithm commands are broadcast).
pub const DST_AUDIO: u16 = 0xFFFF;
pub const REPLY_OFFSET: u16 = 0x80;
pub const HEADER_LEN: usize = 14;

pub fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub dst: u16,
    pub src: u16,
    pub cmd: u16,
    pub payload: Vec<u8>,
    pub crc_ok: bool,
}

impl Frame {
    pub fn request(dst: u16, cmd: u16, payload: Vec<u8>) -> Self {
        Self { dst, src: HOST, cmd, payload, crc_ok: true }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER_LEN + self.payload.len());
        for v in [MAGIC, VERSION, self.dst, self.src, self.cmd, self.payload.len() as u16, 0] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&self.payload);
        let crc = crc16_xmodem(&b);
        b[12..14].copy_from_slice(&crc.to_be_bytes());
        b
    }

    /// Integer value of a reply, decoded by payload length.
    pub fn value(&self) -> Option<u32> {
        match self.payload.len() {
            1 => Some(self.payload[0] as u32),
            2 => Some(u16::from_be_bytes([self.payload[0], self.payload[1]]) as u32),
            4 => Some(u32::from_be_bytes(self.payload[..4].try_into().unwrap())),
            _ => None,
        }
    }
}

/// Stream parser: feed raw report bytes, pull out complete frames.
#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
}

impl Parser {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            let start = self.buf.windows(2).position(|w| w == MAGIC.to_be_bytes())?;
            self.buf.drain(..start);
            if self.buf.len() < HEADER_LEN {
                return None;
            }
            let be = |i: usize| u16::from_be_bytes([self.buf[i], self.buf[i + 1]]);
            let len = be(10) as usize;
            if be(2) != VERSION || len > 4096 {
                self.buf.drain(..2); // false magic match, resync
                continue;
            }
            if self.buf.len() < HEADER_LEN + len {
                return None;
            }
            let mut raw: Vec<u8> = self.buf.drain(..HEADER_LEN + len).collect();
            let crc = u16::from_be_bytes([raw[12], raw[13]]);
            raw[12] = 0;
            raw[13] = 0;
            let frame = Frame {
                dst: u16::from_be_bytes([raw[4], raw[5]]),
                src: u16::from_be_bytes([raw[6], raw[7]]),
                cmd: u16::from_be_bytes([raw[8], raw[9]]),
                payload: raw[HEADER_LEN..].to_vec(),
                crc_ok: crc16_xmodem(&raw) == crc,
            };
            return Some(frame);
        }
    }
}

/// Does `f` answer `req`? Replies normally carry `cmd + 0x80`, with firmware 0.10 quirks:
/// - getWdrState (0x47) is answered as 0xCD (getFlip's reply ID) with a 1-byte payload,
///   while a real getFlip reply has 4 bytes.
/// - set commands are acked with a generic frame (seen: 0xC0 + 4-byte status 0), so any
///   frame arriving after a set (the queue is drained first) is taken as its ack.
pub fn is_reply(req: &Frame, f: &Frame) -> bool {
    if f.cmd == req.cmd.wrapping_add(REPLY_OFFSET) {
        return !(req.cmd == cmd::GET_FLIP && f.payload.len() == 1);
    }
    if req.cmd == cmd::GET_WDR {
        return f.cmd == cmd::GET_FLIP + REPLY_OFFSET && f.payload.len() == 1;
    }
    !req.payload.is_empty()
}

/// Wire command IDs.
pub mod cmd {
    /// Product / hardware / firmware / serial strings (dst 0xFFFF).
    pub const GET_DEVICE_INFO: u16 = 0x0002;
    pub const SET_VIDEO_MODE: u16 = 0x0021;
    pub const GET_VIDEO_MODE: u16 = 0x0022;
    pub const SET_VIDEO_TRACK_MODE: u16 = 0x0031;
    pub const GET_VIDEO_TRACK_MODE: u16 = 0x0032;
    pub const SET_MIRROR: u16 = 0x0033;
    pub const GET_MIRROR: u16 = 0x0034;
    pub const GET_SPEAKER_TRACK_DELAY: u16 = 0x0036;
    pub const GET_SPLIT_SCREEN_NUMBER: u16 = 0x0038;
    pub const GET_VERTICAL_SCREEN_MODE: u16 = 0x0145;
    pub const SET_POWER_LINE: u16 = 0x0040;
    pub const GET_POWER_LINE: u16 = 0x0041;
    pub const SET_WDR: u16 = 0x0046;
    pub const GET_WDR: u16 = 0x0047;
    pub const SET_OSD_MIRROR: u16 = 0x0048;
    pub const GET_OSD_MIRROR: u16 = 0x0049;
    pub const SET_FLIP: u16 = 0x004C;
    pub const GET_FLIP: u16 = 0x004D;
    pub const GET_NOISE_SUPPRESSION: u16 = 0x004E;
    pub const SET_NOISE_SUPPRESSION: u16 = 0x004F;
    pub const GET_REVERB_SUPPRESSION: u16 = 0x0051;
    pub const SET_REVERB_SUPPRESSION: u16 = 0x0052;
    pub const GET_ECHO_CANCELLATION: u16 = 0x0053;
    pub const SET_ECHO_CANCELLATION: u16 = 0x0054;
    pub const RESET_AUDIO_ALGORITHM: u16 = 0x0060;
    pub const GET_MUTE_LIGHT: u16 = 0x0061;
    pub const GET_UAC_STATE: u16 = 0x002C;
    pub const GET_USB_SPEED_MODE: u16 = 0x0070;
    pub const GET_PRIVACY: u16 = 0x0074;
    pub const GET_IMAGE_STYLE: u16 = 0x0133;
    pub const GET_PIP_MODE: u16 = 0x0135;
    pub const SET_FRAME_RATE_SWITCH: u16 = 0x0202;
    pub const GET_FRAME_RATE_SWITCH: u16 = 0x0203;
    pub const GET_WATERMARK: u16 = 0x020E;
    pub const SET_COMBO_KEY: u16 = 0x020F;
    pub const GET_COMBO_KEY: u16 = 0x0210;
    pub const GET_HUMAN_DETECTION_BLIND: u16 = 0x0215;
    pub const GET_TIPS_STATUS: u16 = 0x0179;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_xmodem_check_value() {
        assert_eq!(crc16_xmodem(b"123456789"), 0x31C3);
    }

    #[test]
    fn encode_power_line_50hz() {
        let f = Frame::request(DST_VIDEO, cmd::SET_POWER_LINE, vec![1]);
        let b = f.encode();
        assert_eq!(&b[..12], &[0xFF, 0xA5, 0, 1, 0, 2, 0, 1, 0, 0x40, 0, 1]);
        assert_eq!(b[14], 1);
        assert_eq!(b.len(), 15);
    }

    #[test]
    fn roundtrip_through_parser_with_padding() {
        let f = Frame::request(DST_AUDIO, cmd::GET_NOISE_SUPPRESSION + REPLY_OFFSET, vec![0, 0, 0, 2]);
        let mut p = Parser::default();
        let mut stream = vec![0u8; 3];
        stream.extend(f.encode());
        stream.extend([0u8; 40]);
        p.push(&stream);
        let got = p.next_frame().unwrap();
        assert!(got.crc_ok);
        assert_eq!(got.cmd, f.cmd);
        assert_eq!(got.value(), Some(2));
        assert_eq!(p.next_frame(), None);
    }

    #[test]
    fn wdr_reply_quirk_is_told_apart_from_flip() {
        let get_wdr = Frame::request(DST_VIDEO, cmd::GET_WDR, vec![]);
        let get_flip = Frame::request(DST_VIDEO, cmd::GET_FLIP, vec![]);
        let wdr_reply = Frame::request(1, 0x00CD, vec![1]);
        let flip_reply = Frame::request(1, 0x00CD, vec![0, 0, 0, 0]);
        assert!(is_reply(&get_wdr, &wdr_reply));
        assert!(!is_reply(&get_wdr, &flip_reply));
        assert!(is_reply(&get_flip, &flip_reply));
        assert!(!is_reply(&get_flip, &wdr_reply));
    }

    #[test]
    fn parser_waits_for_split_frame() {
        let b = Frame::request(DST_VIDEO, 0x00C1, vec![1]).encode();
        let mut p = Parser::default();
        p.push(&b[..9]);
        assert_eq!(p.next_frame(), None);
        p.push(&b[9..]);
        assert_eq!(p.next_frame().unwrap().value(), Some(1));
    }
}
