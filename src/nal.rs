//! H.264/H.265 bitstream plumbing: AirPlay sends length-prefixed NAL units and a
//! separate configuration record; the Windows decoders want Annex B start codes.

const START: [u8; 4] = [0, 0, 0, 1];

/// Rewrites 4-byte NAL lengths as start codes, in place. Returns `false` when the
/// lengths do not add up, which means the data is damaged or was decrypted wrongly.
pub fn lengths_to_start_codes(data: &mut [u8]) -> bool {
    let mut pos = 0;
    while pos < data.len() {
        let Some(head) = data.get(pos..pos + 4) else {
            return false;
        };
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if len == 0 || len > data.len() - pos - 4 {
            return false;
        }
        data[pos..pos + 4].copy_from_slice(&START);
        pos += 4 + len;
    }
    true
}

/// Copies `count` NAL units, each behind a 16-bit length, to `out` as Annex B.
fn copy_units<'a>(mut data: &'a [u8], count: usize, out: &mut Vec<u8>) -> Option<&'a [u8]> {
    for _ in 0..count {
        let len = u16::from_be_bytes([*data.first()?, *data.get(1)?]) as usize;
        out.extend_from_slice(&START);
        out.extend_from_slice(data.get(2..2 + len)?);
        data = &data[2 + len..];
    }
    Some(data)
}

/// SPS and PPS from an H.264 `avcC` record.
pub fn avcc_parameter_sets(record: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(record.len() + 16);
    let rest = copy_units(record.get(6..)?, (record[5] & 0x1f) as usize, &mut out)?;
    copy_units(rest.get(1..)?, rest[0] as usize, &mut out)?;
    (!out.is_empty()).then_some(out)
}

/// VPS, SPS and PPS from the `hvcC` box inside an H.265 `hvc1` sample entry.
pub fn hvcc_parameter_sets(entry: &[u8]) -> Option<Vec<u8>> {
    let at = entry.windows(4).position(|w| w == b"hvcC")? + 4;
    let record = entry.get(at..)?;
    let arrays = *record.get(22)?;
    let mut rest = &record[23..];
    let mut out = Vec::with_capacity(record.len() + 16);
    for _ in 0..arrays {
        let count = u16::from_be_bytes([*rest.get(1)?, *rest.get(2)?]) as usize;
        rest = copy_units(&rest[3..], count, &mut out)?;
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_lengths_in_place() {
        let mut d = vec![0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41];
        assert!(lengths_to_start_codes(&mut d));
        assert_eq!(d, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn rejects_damaged_data() {
        assert!(!lengths_to_start_codes(&mut [0, 0, 0, 9, 1, 2]));
        assert!(!lengths_to_start_codes(&mut [0, 0, 0, 1, 1, 2]));
        assert!(!lengths_to_start_codes(&mut [0xff; 32]));
    }

    #[test]
    fn reads_avcc() {
        let rec = [1, 100, 0, 40, 0xff, 0xe1, 0, 2, 0x67, 9, 1, 0, 1, 0x68];
        assert_eq!(
            avcc_parameter_sets(&rec).unwrap(),
            [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]
        );
        assert!(avcc_parameter_sets(&rec[..9]).is_none());
        assert!(avcc_parameter_sets(&[]).is_none());
    }

    #[test]
    fn reads_hvcc() {
        let mut entry = b"\0\0\0\0hvc1....hvcC".to_vec();
        entry.extend([0u8; 22]);
        entry.extend([1, 0xa0, 0, 1, 0, 2, 0x40, 1]);
        assert_eq!(
            hvcc_parameter_sets(&entry).unwrap(),
            [0, 0, 0, 1, 0x40, 1]
        );
    }
}
