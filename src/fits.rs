//! FITS reader: the first image in a `.fits` / `.fit` / `.fts` file, as
//! written by PixInsight, N.I.N.A., Siril, APT, SharpCap and most capture
//! software. Parsing and decoding are done by `fitsio-pure` (pure Rust).
//!
//! Supported: BITPIX 8, 16, 32, 64, -32, -64; NAXIS = 2 (mono) or 3 with
//! NAXIS3 = 1 or 3 (RGB planes); BZERO / BSCALE; ROWORDER; the image in the
//! primary HDU, else the first image extension, tile-compressed (RICE_1,
//! GZIP_1, HCOMPRESS_1, PLIO_1) included.
//!
//! The decoded image is handed over as [`XisfImageData`] so the rest of the
//! pipeline is shared with XISF.

use std::borrow::Cow;
use std::path::Path;

use fitsio_pure::hdu::{parse_fits, Hdu, HduInfo};
use fitsio_pure::header::Card;
use fitsio_pure::image::{read_image_data, serialize_image};
use fitsio_pure::value::Value;

use crate::xisf::{SampleFormat, XisfError, XisfImageData};

const BLOCK: usize = 2880;

type Result<T> = std::result::Result<T, XisfError>;

macro_rules! bail {
    ($($arg:tt)*) => {
        return Err(XisfError(format!($($arg)*)))
    };
}

pub fn read(path: &Path) -> Result<XisfImageData> {
    let bytes = std::fs::read(path).map_err(|e| XisfError(format!("cannot read file: {e}")))?;
    parse(&bytes)
}

/// Parse an in-memory FITS file.
pub fn parse(bytes: &[u8]) -> Result<XisfImageData> {
    if bytes.len() < BLOCK || !bytes.starts_with(b"SIMPLE  =") {
        bail!("Not a FITS file (missing SIMPLE card).");
    }

    let fits = parse_fits(bytes).map_err(|e| XisfError(format!("Invalid FITS file: {e}")))?;
    let primary = fits.primary();
    if Header::find(&primary.cards, "SIMPLE") != Some(Value::Logical(true)) {
        bail!("Non-standard FITS file (SIMPLE is not T).");
    }

    // The primary image, else the first image extension (plain or tile-compressed).
    let (hdu, bitpix, naxes) = fits
        .iter()
        .find_map(|hdu| match &hdu.info {
            HduInfo::Primary { bitpix, naxes } | HduInfo::Image { bitpix, naxes }
                if !naxes.is_empty() =>
            {
                Some((hdu, *bitpix, naxes.as_slice()))
            }
            HduInfo::CompressedImage {
                zbitpix, znaxes, ..
            } => Some((hdu, *zbitpix, znaxes.as_slice())),
            _ => None,
        })
        .ok_or_else(|| {
            XisfError("No image found in the primary HDU or in an image extension.".into())
        })?;
    // Keywords come from the image's own HDU, then (for an extension) the primary.
    let header = Header {
        image: &hdu.cards,
        primary: (!std::ptr::eq(hdu, primary)).then_some(primary.cards.as_slice()),
    };

    let axis = |n: usize| -> Result<u32> {
        u32::try_from(naxes[n - 1])
            .map_err(|_| XisfError(format!("NAXIS{n} = {} is too large.", naxes[n - 1])))
    };
    let (width, height, channels) = match naxes.len() {
        2 => (axis(1)?, axis(2)?, 1),
        3 => {
            let c = axis(3)?;
            if c != 1 && c != 3 {
                bail!("Unsupported NAXIS3 = {c} (only 1 or 3 channel images are handled).");
            }
            (axis(1)?, axis(2)?, c)
        }
        n => bail!("Unsupported NAXIS = {n} (only 2-D images and 3-plane RGB are handled)."),
    };
    if width == 0 || height == 0 {
        bail!("Image has zero size.");
    }

    let bytes_per_sample = match bitpix {
        8 => 1,
        16 => 2,
        32 => 4,
        64 => 8,
        -32 => 4,
        -64 => 8,
        other => bail!("Unsupported BITPIX = {other}."),
    };
    let count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(channels as usize))
        .ok_or_else(|| XisfError("Image dimensions overflow".into()))?;
    let data_len = count * bytes_per_sample;
    let data = image_bytes(bytes, hdu, data_len)?;
    let data = &data[..];

    let bzero = header.image_float("BZERO").unwrap_or(0.0);
    let bscale = header.image_float("BSCALE").unwrap_or(1.0);
    let scaled = bzero != 0.0 || bscale != 1.0;

    // FITS stores the first row at the *bottom* of the image unless the
    // writer says otherwise via the (non-standard but widely used) ROWORDER
    // keyword.
    let bottom_up = !matches!(
        header.string("ROWORDER").as_deref(),
        Some(s) if s.eq_ignore_ascii_case("TOP-DOWN")
    );

    let (w, h, c) = (width as usize, height as usize, channels as usize);
    let plane = w * h;

    // Fast paths: sample formats the rest of the pipeline reads natively.
    // Everything else (signed integers, BZERO/BSCALE) is converted to f32.
    let (format, raw_data) = match (bitpix, scaled) {
        (8, false) => (SampleFormat::UInt8, flip_rows(data, w, h, c, 1, bottom_up)),
        (-32, false) => (SampleFormat::Float32, flip_rows(data, w, h, c, 4, bottom_up)),
        (-64, false) => (SampleFormat::Float64, flip_rows(data, w, h, c, 8, bottom_up)),
        _ => {
            let mut out = vec![0u8; count * 4];
            for ch in 0..c {
                for y in 0..h {
                    let dst_y = if bottom_up { h - 1 - y } else { y };
                    for x in 0..w {
                        let i = ch * plane + y * w + x;
                        let raw = read_sample(bitpix, &data[i * bytes_per_sample..]);
                        let v = (bzero + bscale * raw) as f32;
                        let o = (ch * plane + dst_y * w + x) * 4;
                        out[o..o + 4].copy_from_slice(&v.to_be_bytes());
                    }
                }
            }
            (SampleFormat::Float32, out)
        }
    };

    let object = header
        .string("OBJECT")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let coords = crate::wcs::from_keywords(&|k| header.value(k), width, height);

    Ok(XisfImageData {
        width,
        height,
        channels,
        format,
        planar: true,
        big_endian: true,
        raw_data,
        object,
        coords,
    })
}

/// Read one big-endian sample as f64.
#[inline]
fn read_sample(bitpix: i64, b: &[u8]) -> f64 {
    match bitpix {
        8 => b[0] as f64,
        16 => i16::from_be_bytes([b[0], b[1]]) as f64,
        32 => i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64,
        64 => i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f64,
        -32 => f32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64,
        -64 => f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        _ => 0.0,
    }
}

/// Copy planar sample bytes, reversing the row order of every plane when
/// `flip` is set.
fn flip_rows(data: &[u8], w: usize, h: usize, c: usize, bps: usize, flip: bool) -> Vec<u8> {
    if !flip {
        return data.to_vec();
    }
    let row = w * bps;
    let plane = row * h;
    let mut out = vec![0u8; data.len()];
    for ch in 0..c {
        for y in 0..h {
            let src = ch * plane + y * row;
            let dst = ch * plane + (h - 1 - y) * row;
            out[dst..dst + row].copy_from_slice(&data[src..src + row]);
        }
    }
    out
}

/// The pixel bytes of an image HDU, big-endian as stored in a plain FITS
/// data unit; a tile-compressed image is decompressed into that layout.
fn image_bytes<'a>(bytes: &'a [u8], hdu: &Hdu, data_len: usize) -> Result<Cow<'a, [u8]>> {
    if matches!(hdu.info, HduInfo::CompressedImage { .. }) {
        let pixels = read_image_data(bytes, hdu)
            .map_err(|e| XisfError(format!("Cannot decompress image: {e}")))?;
        let mut data = serialize_image(&pixels);
        data.truncate(data_len);
        return Ok(Cow::Owned(data));
    }
    bytes
        .get(hdu.data_start..hdu.data_start + data_len)
        .map(Cow::Borrowed)
        .ok_or_else(|| {
            XisfError(format!(
                "Pixel data truncated: need {data_len} bytes after the header, file has {}.",
                bytes.len().saturating_sub(hdu.data_start)
            ))
        })
}

/// Header keywords of the image HDU, falling back to the primary header when
/// the image is in an extension.
struct Header<'a> {
    image: &'a [Card],
    primary: Option<&'a [Card]>,
}

impl Header<'_> {
    fn find(cards: &[Card], key: &str) -> Option<Value> {
        cards
            .iter()
            .find(|c| c.keyword_str() == key && c.value.is_some())
            .and_then(|c| c.value.clone())
    }

    fn get(&self, key: &str) -> Option<Value> {
        Self::find(self.image, key).or_else(|| Self::find(self.primary?, key))
    }

    /// A number from the image HDU only (BZERO / BSCALE never carry over).
    fn image_float(&self, key: &str) -> Option<f64> {
        match Self::find(self.image, key)? {
            Value::Integer(v) => Some(v as f64),
            Value::Float(v) => Some(v),
            _ => None,
        }
    }

    /// Any value as text: strings unquoted, numbers and logicals as FITS text.
    fn value(&self, key: &str) -> Option<String> {
        match self.get(key)? {
            Value::String(s) => Some(s.trim_end().to_string()),
            Value::Integer(v) => Some(v.to_string()),
            Value::Float(v) => Some(v.to_string()),
            Value::Logical(b) => Some(if b { "T" } else { "F" }.to_string()),
            _ => None,
        }
        .filter(|s| !s.is_empty())
    }

    /// A string value, trailing blanks removed.
    fn string(&self, key: &str) -> Option<String> {
        match self.get(key)? {
            Value::String(s) => Some(s.trim_end().to_string()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fitsio_pure::image_writer::ImageWriter;

    #[test]
    fn image_extension_inherits_primary_keywords() {
        let object = Card::new("OBJECT", Value::String("M 13".into())).unwrap();
        let primary = ImageWriter::primary(Vec::new(), 8, &[], &[object])
            .unwrap()
            .finish()
            .unwrap();
        let mut ext = ImageWriter::image_extension(primary, 16, &[2, 2], &[]).unwrap();
        ext.write_samples(&[1i16, 2, 3, 4]).unwrap();
        let img = parse(&ext.finish().unwrap()).unwrap();

        assert_eq!((img.width, img.height, img.channels), (2, 2, 1));
        assert_eq!(img.object.as_deref(), Some("M 13"));
        // Signed 16-bit converts to f32, rows flipped to top-down.
        let px: Vec<f32> = img
            .raw_data
            .chunks(4)
            .map(|b| f32::from_be_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(px, [3.0, 4.0, 1.0, 2.0]);
    }
}
