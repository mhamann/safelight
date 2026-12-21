//! Writing EXIF into exported JPEGs, so photo apps (Google Photos, Apple Photos) sort
//! exports by when they were taken and show camera details.

use std::io::Cursor;

use exif::experimental::Writer;
use exif::{Field, In, Rational, SRational, Tag, Value};
use safelight_core::PhotoMetadata;

fn ascii(tag: Tag, s: &str) -> Field {
    Field {
        tag,
        ifd_num: In::PRIMARY,
        value: Value::Ascii(vec![s.as_bytes().to_vec()]),
    }
}

/// Approximate a positive float as a rational with a sensible denominator.
fn rational(v: f32, denom: u32) -> Value {
    Value::Rational(vec![Rational {
        num: (v * denom as f32).round().max(0.0) as u32,
        denom,
    }])
}

/// Exposure times read best as `1/250`.
fn exposure_rational(seconds: f32) -> Value {
    if seconds > 0.0 && seconds < 1.0 {
        Value::Rational(vec![Rational {
            num: 1,
            denom: (1.0 / seconds).round() as u32,
        }])
    } else {
        rational(seconds, 10)
    }
}

/// A TIFF-structured EXIF block (what goes after `Exif\0\0` in a JPEG APP1 segment).
/// Orientation is always 1: exports are written already rotated.
pub fn exif_block(m: &PhotoMetadata, software: &str) -> Option<Vec<u8>> {
    let mut fields = vec![
        Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![1]),
        },
        ascii(Tag::Software, software),
    ];
    if let Some(t) = m.capture_time {
        let s = t.format("%Y:%m:%d %H:%M:%S").to_string();
        fields.push(ascii(Tag::DateTimeOriginal, &s));
        fields.push(ascii(Tag::DateTimeDigitized, &s));
        fields.push(ascii(Tag::DateTime, &s));
        let millis = t.and_utc().timestamp_subsec_millis();
        if millis > 0 {
            fields.push(ascii(Tag::SubSecTimeOriginal, &format!("{millis:03}")));
        }
    }
    if let Some(offset) = &m.capture_offset {
        fields.push(ascii(Tag::OffsetTimeOriginal, offset));
    }
    let mut push_text = |tag, v: &Option<String>| {
        if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
            fields.push(ascii(tag, v));
        }
    };
    push_text(Tag::Make, &m.camera_make);
    push_text(Tag::Model, &m.camera_model);
    push_text(Tag::LensModel, &m.lens);
    push_text(Tag::BodySerialNumber, &m.camera_serial);
    push_text(Tag::Artist, &m.artist);
    push_text(Tag::Copyright, &m.copyright);
    if let Some(f) = m.aperture {
        fields.push(Field {
            tag: Tag::FNumber,
            ifd_num: In::PRIMARY,
            value: rational(f, 10),
        });
    }
    if let Some(t) = m.exposure_time {
        fields.push(Field {
            tag: Tag::ExposureTime,
            ifd_num: In::PRIMARY,
            value: exposure_rational(t),
        });
    }
    if let Some(fl) = m.focal_length_mm {
        fields.push(Field {
            tag: Tag::FocalLength,
            ifd_num: In::PRIMARY,
            value: rational(fl, 10),
        });
    }
    if let Some(iso) = m.iso.and_then(|i| u16::try_from(i).ok()) {
        fields.push(Field {
            tag: Tag::PhotographicSensitivity,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![iso]),
        });
    }
    if let Some(ev) = m.exposure_bias {
        fields.push(Field {
            tag: Tag::ExposureBiasValue,
            ifd_num: In::PRIMARY,
            value: Value::SRational(vec![SRational {
                num: (ev * 100.0).round() as i32,
                denom: 100,
            }]),
        });
    }
    if let (Some(lat), Some(lon)) = (m.gps_lat, m.gps_lon) {
        let dms = |v: f64| {
            let v = v.abs();
            let d = v.floor();
            let m = ((v - d) * 60.0).floor();
            let s = ((v - d) * 60.0 - m) * 60.0;
            Value::Rational(vec![
                Rational {
                    num: d as u32,
                    denom: 1,
                },
                Rational {
                    num: m as u32,
                    denom: 1,
                },
                Rational {
                    num: (s * 1000.0).round() as u32,
                    denom: 1000,
                },
            ])
        };
        fields.push(ascii(
            Tag::GPSLatitudeRef,
            if lat < 0.0 { "S" } else { "N" },
        ));
        fields.push(Field {
            tag: Tag::GPSLatitude,
            ifd_num: In::PRIMARY,
            value: dms(lat),
        });
        fields.push(ascii(
            Tag::GPSLongitudeRef,
            if lon < 0.0 { "W" } else { "E" },
        ));
        fields.push(Field {
            tag: Tag::GPSLongitude,
            ifd_num: In::PRIMARY,
            value: dms(lon),
        });
    }

    let mut writer = Writer::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out, false).ok()?;
    Some(out.into_inner())
}

/// Insert an EXIF block into a baseline JPEG as an APP1 segment right after SOI.
pub fn jpeg_with_exif(jpeg: Vec<u8>, exif: &[u8]) -> Vec<u8> {
    let len = exif.len() + 8; // length field (2) + "Exif\0\0" (6) + data
    if jpeg.len() < 2 || jpeg[..2] != [0xFF, 0xD8] || len > u16::MAX as usize {
        return jpeg;
    }
    let mut out = Vec::with_capacity(jpeg.len() + len + 2);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    out.extend_from_slice(&(len as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(exif);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn exported_jpeg_carries_readable_exif() {
        let meta = PhotoMetadata {
            capture_time: NaiveDate::from_ymd_opt(2025, 12, 25)
                .unwrap()
                .and_hms_milli_opt(9, 30, 15, 250),
            capture_offset: Some("-05:00".into()),
            camera_make: Some("Canon".into()),
            camera_model: Some("EOS R5".into()),
            lens: Some("RF24-70mm F2.8 L IS USM".into()),
            aperture: Some(2.8),
            exposure_time: Some(1.0 / 250.0),
            focal_length_mm: Some(50.0),
            iso: Some(400),
            exposure_bias: Some(-0.67),
            gps_lat: Some(35.7796),
            gps_lon: Some(-78.6382),
            ..Default::default()
        };
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(16, 8));
        let mut jpeg = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let tagged = jpeg_with_exif(jpeg, &exif_block(&meta, "Safelight test").unwrap());

        assert!(
            image::load_from_memory(&tagged).is_ok(),
            "still a valid JPEG"
        );
        let parsed = exif::Reader::new()
            .read_from_container(&mut Cursor::new(&tagged))
            .unwrap();
        let back = crate::metadata_from_exif_for_tests(&parsed);
        assert_eq!(back.capture_time, meta.capture_time);
        assert_eq!(back.camera_model.as_deref(), Some("EOS R5"));
        assert_eq!(back.lens.as_deref(), Some("RF24-70mm F2.8 L IS USM"));
        assert_eq!(back.iso, Some(400));
        assert!((back.exposure_time.unwrap() - 0.004).abs() < 1e-6);
        assert_eq!(back.orientation, Some(1));
        assert!(
            (back.gps_lat.unwrap() - 35.7796).abs() < 1e-4
                && (back.gps_lon.unwrap() + 78.6382).abs() < 1e-4
        );
    }
}
