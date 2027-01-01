use super::format::{Frame, Stream};
use super::{invalid, Result};

/// Decode a CRC16-verified FLAC frame and pack `[skip..skip + count]` as
/// interleaved signed little-endian PCM matching `format::write_verbatim`.
pub(crate) fn decode_slice(
    frame: &Frame,
    stream: &Stream,
    skip: usize,
    count: usize,
) -> Result<Vec<u8>> {
    let block = usize::from(frame.block);
    if count == 0 || skip.checked_add(count).map_or(true, |end| end > block) {
        return Err(invalid("boundary slice out of FLAC frame bounds"));
    }
    if !matches!(stream.channels, 1 | 2) || !matches!(stream.depth, 16 | 24) {
        return Err(invalid("unsupported FLAC format for boundary decode"));
    }
    let valid_assignment = match stream.channels {
        1 => frame.assignment == 0,
        2 => matches!(frame.assignment, 1 | 8 | 9 | 10),
        _ => false,
    };
    if !valid_assignment {
        return Err(invalid("invalid FLAC channel assignment for stream"));
    }
    if frame
        .payload
        .checked_add(2)
        .map_or(true, |min| frame.bytes.len() < min)
    {
        return Err(invalid("truncated FLAC frame payload"));
    }
    let payload = &frame.bytes[frame.payload..frame.bytes.len() - 2];
    let mut bits = BitReader::new(payload);
    let mut channels = Vec::with_capacity(usize::from(stream.channels));
    for channel in 0..stream.channels {
        let extra = (frame.assignment == 8 && channel == 1)
            || (frame.assignment == 9 && channel == 0)
            || (frame.assignment == 10 && channel == 1);
        let depth = u32::from(stream.depth) + u32::from(extra);
        channels.push(decode_subframe(&mut bits, block, depth)?);
    }
    if bits.remaining != 0 && bits.read_bits(bits.remaining)? != 0 {
        return Err(invalid("nonzero FLAC frame padding"));
    }
    if bits.pos != payload.len() {
        return Err(invalid("trailing bytes in FLAC frame payload"));
    }

    decorrelate(&mut channels, frame.assignment, stream.depth)?;

    let width = usize::from(stream.depth / 8);
    let total_bytes = count
        .checked_mul(usize::from(stream.channels))
        .and_then(|n| n.checked_mul(width))
        .ok_or_else(|| invalid("boundary PCM size overflow"))?;
    let mut pcm = Vec::with_capacity(total_bytes);
    for index in skip..skip + count {
        for channel in &channels {
            let bytes = channel[index].to_le_bytes();
            pcm.extend_from_slice(&bytes[..width]);
        }
    }
    Ok(pcm)
}

struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    byte: u8,
    remaining: u32,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            byte: 0,
            remaining: 0,
        }
    }

    fn read_bits(&mut self, mut count: u32) -> Result<u64> {
        if count > 32 {
            return Err(invalid("internal bit width exceeds 32"));
        }
        let mut value = 0u64;
        while count > 0 {
            if self.remaining == 0 {
                let Some(&next) = self.bytes.get(self.pos) else {
                    return Err(invalid("unexpected end of FLAC frame payload"));
                };
                self.pos += 1;
                self.byte = next;
                self.remaining = 8;
            }
            let take = count.min(self.remaining);
            self.remaining -= take;
            let mask = (1u64 << take) - 1;
            value = (value << take) | ((u64::from(self.byte) >> self.remaining) & mask);
            count -= take;
        }
        Ok(value)
    }

    fn read_signed(&mut self, count: u32) -> Result<i64> {
        if count == 0 || count > 32 {
            return Err(invalid("invalid signed bit width"));
        }
        let raw = self.read_bits(count)?;
        let shift = 64 - count;
        Ok(((raw << shift) as i64) >> shift)
    }

    fn read_unary(&mut self) -> Result<u64> {
        let mut count = 0u64;
        loop {
            if self.remaining == 0 {
                let Some(&next) = self.bytes.get(self.pos) else {
                    return Err(invalid("unexpected end of FLAC frame payload"));
                };
                self.pos += 1;
                self.byte = next;
                self.remaining = 8;
            }
            let shifted = self.byte << (8 - self.remaining);
            if shifted != 0 {
                let zeros = shifted.leading_zeros();
                self.remaining -= zeros + 1;
                return count
                    .checked_add(u64::from(zeros))
                    .ok_or_else(|| invalid("unary overflow"));
            }
            count = count
                .checked_add(u64::from(self.remaining))
                .ok_or_else(|| invalid("unary overflow"))?;
            self.remaining = 0;
        }
    }
}

fn decode_subframe(
    bits: &mut BitReader<'_>,
    block: usize,
    subframe_depth: u32,
) -> Result<Vec<i32>> {
    if bits.read_bits(1)? != 0 {
        return Err(invalid("invalid subframe zero bit"));
    }
    let kind = bits.read_bits(6)? as u32;
    let wasted = if bits.read_bits(1)? != 0 {
        let w = bits
            .read_unary()?
            .checked_add(1)
            .ok_or_else(|| invalid("wasted bits overflow"))?;
        if w >= u64::from(subframe_depth) {
            return Err(invalid("invalid wasted sample bits"));
        }
        w as u32
    } else {
        0
    };
    let effective_depth = subframe_depth - wasted;
    let min_eff = -(1i64 << (effective_depth - 1));
    let max_eff = (1i64 << (effective_depth - 1)) - 1;

    let mut samples = Vec::with_capacity(block);
    match kind {
        0 => {
            let value = bits.read_signed(effective_depth)?;
            samples.resize(block, value as i32);
        }
        1 => {
            for _ in 0..block {
                samples.push(bits.read_signed(effective_depth)? as i32);
            }
        }
        8..=12 => {
            let order = (kind - 8) as usize;
            if order > block {
                return Err(invalid("predictor order exceeds block"));
            }
            for _ in 0..order {
                samples.push(bits.read_signed(effective_depth)? as i32);
            }
            let residuals = decode_residual(bits, block, order)?;
            for residual in residuals {
                let len = samples.len();
                let pred: i64 = match order {
                    0 => 0,
                    1 => i64::from(samples[len - 1]),
                    2 => 2 * i64::from(samples[len - 1]) - i64::from(samples[len - 2]),
                    3 => {
                        3 * i64::from(samples[len - 1])
                            - 3 * i64::from(samples[len - 2])
                            + i64::from(samples[len - 3])
                    }
                    4 => {
                        4 * i64::from(samples[len - 1])
                            - 6 * i64::from(samples[len - 2])
                            + 4 * i64::from(samples[len - 3])
                            - i64::from(samples[len - 4])
                    }
                    _ => unreachable!(),
                };
                let value = pred
                    .checked_add(residual)
                    .ok_or_else(|| invalid("FIXED predictor sample overflow"))?;
                if value < min_eff || value > max_eff {
                    return Err(invalid("FIXED decoded sample exceeds subframe bit depth"));
                }
                samples.push(value as i32);
            }
        }
        32..=63 => {
            let order = (kind - 31) as usize;
            if order > block {
                return Err(invalid("predictor order exceeds block"));
            }
            for _ in 0..order {
                samples.push(bits.read_signed(effective_depth)? as i32);
            }
            let precision = bits.read_bits(4)? as u32 + 1;
            if precision == 16 {
                return Err(invalid("invalid LPC precision"));
            }
            let shift = bits.read_bits(5)? as u32;
            if shift >= 16 {
                return Err(invalid("negative LPC quantization shift"));
            }
            let mut coeffs = [0i64; 32];
            for coeff in &mut coeffs[..order] {
                *coeff = bits.read_signed(precision)?;
            }
            let residuals = decode_residual(bits, block, order)?;
            for residual in residuals {
                let len = samples.len();
                let mut sum = 0i64;
                for (j, &coeff) in coeffs[..order].iter().enumerate() {
                    sum += coeff * i64::from(samples[len - 1 - j]);
                }
                let pred = sum >> shift;
                let value = pred
                    .checked_add(residual)
                    .ok_or_else(|| invalid("LPC predictor sample overflow"))?;
                if value < min_eff || value > max_eff {
                    return Err(invalid("LPC decoded sample exceeds subframe bit depth"));
                }
                samples.push(value as i32);
            }
        }
        _ => return Err(invalid("reserved FLAC subframe type")),
    }

    if wasted > 0 {
        for sample in &mut samples {
            *sample = (i64::from(*sample) << wasted) as i32;
        }
    }
    Ok(samples)
}

fn decode_residual(bits: &mut BitReader<'_>, block: usize, order: usize) -> Result<Vec<i64>> {
    let method = bits.read_bits(2)? as u32;
    if method > 1 {
        return Err(invalid("reserved residual coding method"));
    }
    let partition_order = bits.read_bits(4)? as u32;
    let partitions = 1usize << partition_order;
    if block % partitions != 0 || block / partitions < order {
        return Err(invalid("invalid residual partition geometry"));
    }
    let param_bits = 4 + method;
    let escape = (1u32 << param_bits) - 1;
    let mut residuals = Vec::with_capacity(block - order);
    for partition in 0..partitions {
        let param = bits.read_bits(param_bits)? as u32;
        let count = block / partitions - if partition == 0 { order } else { 0 };
        if param == escape {
            let raw_bits = bits.read_bits(5)? as u32;
            if raw_bits == 0 {
                residuals.resize(residuals.len() + count, 0);
            } else {
                for _ in 0..count {
                    residuals.push(bits.read_signed(raw_bits)?);
                }
            }
        } else {
            let max_quotient = u64::MAX >> param;
            for _ in 0..count {
                let quotient = bits.read_unary()?;
                if quotient > max_quotient {
                    return Err(invalid("Rice quotient overflow"));
                }
                let remainder = if param == 0 {
                    0
                } else {
                    bits.read_bits(param)?
                };
                let folded = (quotient << param) | remainder;
                let signed = ((folded >> 1) as i64) ^ -((folded & 1) as i64);
                residuals.push(signed);
            }
        }
    }
    Ok(residuals)
}

fn decorrelate(channels: &mut [Vec<i32>], assignment: u8, depth: u8) -> Result<()> {
    let min_sample = -(1i64 << (depth - 1));
    let max_sample = (1i64 << (depth - 1)) - 1;
    let check = |value: i64| -> Result<i32> {
        if value < min_sample || value > max_sample {
            return Err(invalid("decoded FLAC sample exceeds stream bit depth"));
        }
        Ok(value as i32)
    };
    match assignment {
        0 => {
            for sample in &mut channels[0] {
                *sample = check(i64::from(*sample))?;
            }
        }
        1 => {
            let (left_ch, right_ch) = channels.split_at_mut(1);
            for (l, r) in left_ch[0].iter_mut().zip(right_ch[0].iter_mut()) {
                *l = check(i64::from(*l))?;
                *r = check(i64::from(*r))?;
            }
        }
        8 => {
            let (left_ch, side_ch) = channels.split_at_mut(1);
            for (l, s) in left_ch[0].iter_mut().zip(side_ch[0].iter_mut()) {
                let left = i64::from(*l);
                let side = i64::from(*s);
                let right = left - side;
                *l = check(left)?;
                *s = check(right)?;
            }
        }
        9 => {
            let (side_ch, right_ch) = channels.split_at_mut(1);
            for (s, r) in side_ch[0].iter_mut().zip(right_ch[0].iter_mut()) {
                let side = i64::from(*s);
                let right = i64::from(*r);
                let left = right + side;
                *s = check(left)?;
                *r = check(right)?;
            }
        }
        10 => {
            let (mid_ch, side_ch) = channels.split_at_mut(1);
            for (m, s) in mid_ch[0].iter_mut().zip(side_ch[0].iter_mut()) {
                let side = i64::from(*s);
                let mid = (i64::from(*m) << 1) | (side & 1);
                let left = (mid + side) >> 1;
                let right = (mid - side) >> 1;
                *m = check(left)?;
                *s = check(right)?;
            }
        }
        _ => return Err(invalid("unsupported FLAC channel assignment")),
    }
    Ok(())
}
