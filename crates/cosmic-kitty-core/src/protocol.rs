//! Kitty Graphics Protocol command parsing and payload decoding.
//!
//! Security boundary: only direct transmission (`t=d`, default) is accepted.
//! File (`t=f`), temp-file (`t=t`), and shared-memory (`t=s`) media are
//! rejected so hostile terminal output cannot probe or read host PC files.

use std::io::Read;

use base64::Engine;
use flate2::read::ZlibDecoder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyAction {
    Transmit,
    TransmitAndDisplay,
    Query,
    Put,
    Delete,
    Frame,
    Animate,
    Compose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyFormat {
    Rgb24,
    Rgba32,
    Png,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyMedium {
    Direct,
    File,
    TempFile,
    SharedMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyDeleteTarget {
    AllVisible { free_data: bool },
    ById { free_data: bool },
    AtCursor { free_data: bool },
    AtCell { free_data: bool },
    ByColumn { free_data: bool },
    ByRow { free_data: bool },
    ByZIndex { free_data: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyCommand {
    pub action: KittyAction,
    pub format: KittyFormat,
    pub medium: KittyMedium,
    pub image_id: u32,
    pub image_number: u32,
    pub placement_id: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub crop_w: u32,
    pub crop_h: u32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub cols: u32,
    pub rows: u32,
    pub z_index: i32,
    pub cursor_movement: u8,
    pub quiet: u8,
    pub more_chunks: bool,
    pub zlib_compressed: bool,
    pub delete: Option<KittyDeleteTarget>,
    pub has_action_key: bool,
}

impl Default for KittyCommand {
    fn default() -> Self {
        Self {
            action: KittyAction::Transmit,
            format: KittyFormat::Rgba32,
            medium: KittyMedium::Direct,
            image_id: 0,
            image_number: 0,
            placement_id: 0,
            src_width: 0,
            src_height: 0,
            crop_x: 0,
            crop_y: 0,
            crop_w: 0,
            crop_h: 0,
            offset_x: 0,
            offset_y: 0,
            cols: 0,
            rows: 0,
            z_index: 0,
            cursor_movement: 0,
            quiet: 0,
            more_chunks: false,
            zlib_compressed: false,
            delete: None,
            has_action_key: false,
        }
    }
}

impl KittyCommand {
    pub fn parse(control: &str) -> Result<Self, String> {
        let mut cmd = Self::default();
        if control.trim().is_empty() {
            return Ok(cmd);
        }

        for pair in control.split(',') {
            if pair.is_empty() {
                continue;
            }
            let Some((key, val)) = pair.split_once('=') else {
                return Err(format!("malformed control pair: {pair}"));
            };
            match key {
                "a" => {
                    cmd.has_action_key = true;
                    cmd.action = match val {
                        "t" => KittyAction::Transmit,
                        "T" => KittyAction::TransmitAndDisplay,
                        "q" => KittyAction::Query,
                        "p" => KittyAction::Put,
                        "d" => KittyAction::Delete,
                        "f" => KittyAction::Frame,
                        "a" => KittyAction::Animate,
                        "c" => KittyAction::Compose,
                        other => return Err(format!("unsupported action a={other}")),
                    };
                }
                "f" => {
                    cmd.format = match val {
                        "24" => KittyFormat::Rgb24,
                        "32" => KittyFormat::Rgba32,
                        "100" => KittyFormat::Png,
                        other => return Err(format!("unsupported format f={other}")),
                    };
                }
                "t" => {
                    cmd.medium = match val {
                        "d" => KittyMedium::Direct,
                        "f" => KittyMedium::File,
                        "t" => KittyMedium::TempFile,
                        "s" => KittyMedium::SharedMemory,
                        other => return Err(format!("unsupported medium t={other}")),
                    };
                }
                "i" => cmd.image_id = parse_u32(val, "i")?,
                "I" => cmd.image_number = parse_u32(val, "I")?,
                "p" => cmd.placement_id = parse_u32(val, "p")?,
                "s" => cmd.src_width = parse_u32(val, "s")?,
                "v" => cmd.src_height = parse_u32(val, "v")?,
                "x" => cmd.crop_x = parse_u32(val, "x")?,
                "y" => cmd.crop_y = parse_u32(val, "y")?,
                "w" => cmd.crop_w = parse_u32(val, "w")?,
                "h" => cmd.crop_h = parse_u32(val, "h")?,
                "X" => cmd.offset_x = parse_u32(val, "X")?,
                "Y" => cmd.offset_y = parse_u32(val, "Y")?,
                "c" => cmd.cols = parse_u32(val, "c")?,
                "r" => cmd.rows = parse_u32(val, "r")?,
                "z" => {
                    cmd.z_index = val
                        .parse::<i32>()
                        .map_err(|_| format!("invalid i32 for z={val}"))?
                }
                "C" => cmd.cursor_movement = parse_u8(val, "C")?,
                "q" => cmd.quiet = parse_u8(val, "q")?,
                "m" => cmd.more_chunks = parse_u8(val, "m")? == 1,
                "o" => {
                    if val == "z" {
                        cmd.zlib_compressed = true;
                    } else {
                        return Err(format!("unsupported compression o={val}"));
                    }
                }
                "d" => {
                    cmd.delete = Some(match val {
                        "a" => KittyDeleteTarget::AllVisible { free_data: false },
                        "A" => KittyDeleteTarget::AllVisible { free_data: true },
                        "i" => KittyDeleteTarget::ById { free_data: false },
                        "I" => KittyDeleteTarget::ById { free_data: true },
                        "c" => KittyDeleteTarget::AtCursor { free_data: false },
                        "C" => KittyDeleteTarget::AtCursor { free_data: true },
                        "p" => KittyDeleteTarget::AtCell { free_data: false },
                        "P" => KittyDeleteTarget::AtCell { free_data: true },
                        "x" => KittyDeleteTarget::ByColumn { free_data: false },
                        "X" => KittyDeleteTarget::ByColumn { free_data: true },
                        "y" => KittyDeleteTarget::ByRow { free_data: false },
                        "Y" => KittyDeleteTarget::ByRow { free_data: true },
                        "z" => KittyDeleteTarget::ByZIndex { free_data: false },
                        "Z" => KittyDeleteTarget::ByZIndex { free_data: true },
                        other => return Err(format!("unsupported delete target d={other}")),
                    });
                }
                // Ignore unknown optional keys for forward compatibility.
                _ => {}
            }
        }
        Ok(cmd)
    }
}

fn parse_u32(v: &str, name: &str) -> Result<u32, String> {
    v.parse::<u32>()
        .map_err(|_| format!("invalid u32 for {name}={v}"))
}

fn parse_u8(v: &str, name: &str) -> Result<u8, String> {
    v.parse::<u8>()
        .map_err(|_| format!("invalid u8 for {name}={v}"))
}

/// Decodes base64 (ignoring ASCII whitespace), optional zlib (bomb-capped),
/// and converts RGB24/RGBA32/PNG into tightly packed RGBA8888 pixels.
pub fn decode_image_payload(
    raw_b64: &[u8],
    format: KittyFormat,
    src_width: u32,
    src_height: u32,
    zlib_compressed: bool,
    max_decoded_bytes: usize,
) -> Result<(u32, u32, Vec<u8>), String> {
    let cleaned: Vec<u8> = raw_b64
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let decoded_bytes = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .map_err(|e| format!("base64 decode error: {e}"))?;

    let payload = if zlib_compressed {
        let mut decoder = ZlibDecoder::new(decoded_bytes.as_slice());
        let mut out = Vec::new();
        let mut limited = decoder.by_ref().take((max_decoded_bytes as u64) + 1);
        limited
            .read_to_end(&mut out)
            .map_err(|e| format!("zlib decode error: {e}"))?;
        if out.len() > max_decoded_bytes {
            return Err("zlib payload exceeds max decoded image size".into());
        }
        out
    } else {
        decoded_bytes
    };

    match format {
        KittyFormat::Rgba32 => {
            if src_width == 0 || src_height == 0 {
                return Err("f=32 requires non-zero s and v dimensions".into());
            }
            let expected = (src_width as usize)
                .checked_mul(src_height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| "image dimension overflow".to_owned())?;
            if expected > max_decoded_bytes {
                return Err("RGBA image exceeds max decoded image size".into());
            }
            if payload.len() < expected {
                return Err(format!(
                    "RGBA payload too short: got {}, expected {expected}",
                    payload.len()
                ));
            }
            Ok((src_width, src_height, payload[..expected].to_vec()))
        }
        KittyFormat::Rgb24 => {
            if src_width == 0 || src_height == 0 {
                return Err("f=24 requires non-zero s and v dimensions".into());
            }
            let pixels = (src_width as usize)
                .checked_mul(src_height as usize)
                .ok_or_else(|| "image dimension overflow".to_owned())?;
            let expected_rgb = pixels
                .checked_mul(3)
                .ok_or_else(|| "image byte overflow".to_owned())?;
            let expected_rgba = pixels
                .checked_mul(4)
                .ok_or_else(|| "image byte overflow".to_owned())?;
            if expected_rgba > max_decoded_bytes {
                return Err("RGB image exceeds max decoded image size".into());
            }
            if payload.len() < expected_rgb {
                return Err(format!(
                    "RGB payload too short: got {}, expected {expected_rgb}",
                    payload.len()
                ));
            }
            let mut rgba = Vec::with_capacity(expected_rgba);
            for chunk in payload[..expected_rgb].as_chunks::<3>().0 {
                rgba.push(chunk[0]);
                rgba.push(chunk[1]);
                rgba.push(chunk[2]);
                rgba.push(255);
            }
            Ok((src_width, src_height, rgba))
        }
        KittyFormat::Png => {
            let mut decoder = png::Decoder::new(std::io::Cursor::new(&payload));
            decoder
                .set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut reader = decoder
                .read_info()
                .map_err(|e| format!("png header error: {e}"))?;
            let info = reader.info();
            let width = info.width;
            let height = info.height;
            let rgba_bytes = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| "png dimension overflow".to_owned())?;
            if rgba_bytes == 0 || rgba_bytes > max_decoded_bytes {
                return Err("png exceeds max decoded image size".into());
            }
            let mut buf = vec![0u8; reader.output_buffer_size()];
            let frame = reader
                .next_frame(&mut buf)
                .map_err(|e| format!("png decode error: {e}"))?;
            let raw = &buf[..frame.buffer_size()];
            let rgba = match frame.color_type {
                png::ColorType::Rgba => raw.to_vec(),
                png::ColorType::Rgb => {
                    let mut out = Vec::with_capacity(rgba_bytes);
                    for px in raw.as_chunks::<3>().0 {
                        out.extend_from_slice(&[px[0], px[1], px[2], 255]);
                    }
                    out
                }
                png::ColorType::GrayscaleAlpha => {
                    let mut out = Vec::with_capacity(rgba_bytes);
                    for px in raw.as_chunks::<2>().0 {
                        out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                    }
                    out
                }
                png::ColorType::Grayscale => {
                    let mut out = Vec::with_capacity(rgba_bytes);
                    for &g in raw {
                        out.extend_from_slice(&[g, g, g, 255]);
                    }
                    out
                }
                png::ColorType::Indexed => {
                    return Err("unexpected unexpanded indexed png".into());
                }
            };
            Ok((width, height, rgba))
        }
    }
}
