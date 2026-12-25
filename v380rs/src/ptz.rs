//! Camera control packets (pan/tilt/light), sent on the stream socket.
//! Legacy 16-byte control frames; verified live against the device.

// Captured from the official app (16-byte control blobs, sent on the stream socket).
pub const NONE: u8 = 0xe8; // 0x03e8 = 1000, centre/stop
pub const RIGHT: u8 = 0xea; // 0x03ea = 1002
pub const LEFT: u8 = 0xe9; // 0x03e9 = 1001
pub const UP: u8 = 0xeb; // 0x03eb = 1003
pub const DOWN: u8 = 0xec; // 0x03ec = 1004

/// Build a pan/tilt control packet. pan/tilt are one of the constants above.
/// Layout: aa 00 00 00 | e8 03 | e8 03 | <pan> 03 | <tilt> 03 | 00 00 | 01 00
pub fn pantilt(pan: u8, tilt: u8) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 0xaa;
    for off in [4usize, 6, 8, 10] {
        p[off] = 0xe8;
        p[off + 1] = 0x03;
    }
    p[8] = pan;
    p[10] = tilt;
    p[14] = 0x01;
    p
}

pub fn stop() -> [u8; 16] {
    pantilt(NONE, NONE)
}

/// Light control: on/off/auto.
pub fn light(mode: u8) -> [u8; 16] {
    // c4 00 00 00 <mode> 03 00 00 00 01 ...
    let mut p = [0u8; 16];
    p[0] = 0xc4;
    p[4] = mode; // 0xe9 on, 0xea off, 0xeb auto
    p[5] = 0x03;
    p[9] = 0x01;
    p
}

/// Flip / invert the image (toggle upside-down).
pub fn flip() -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 0xbe;
    p[4] = 0xe8;
    p[5] = 0x03;
    p
}

/// Image mode: 0xe9 colour, 0xea black & white, 0xeb auto (day/night).
pub fn image_mode(sel: u8) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 0xc5;
    p[4] = sel;
    p[5] = 0x03;
    p[9] = 0x01;
    p
}

/// Siren / alarm on or off. (Opcode may not exist on every model.)
pub fn siren(on: bool) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 0xb9;
    p[4] = if on { 0xe9 } else { 0xea };
    p[5] = 0x03;
    p[8] = if on { 0x02 } else { 0x01 };
    p
}

pub fn dir_from_str(s: &str) -> Option<(u8, u8)> {
    Some(match s {
        "up" => (NONE, UP),
        "down" => (NONE, DOWN),
        "left" => (LEFT, NONE),
        "right" => (RIGHT, NONE),
        _ => return None,
    })
}
