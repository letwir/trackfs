use super::{invalid, io, Failure, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};

pub(super) const MAX_FRAME: usize = 2 * 1024 * 1024;
pub(crate) const MAX_METADATA: u64 = 64 * 1024 * 1024;

pub(crate) struct Stream {
    pub rate: u32,
    pub channels: u8,
    pub depth: u8,
    pub total: u64,
    pub block: u16,
    pub audio: u64,
    pub file_len: u64,
    pub seekpoint: Option<(u64, u64)>,
}
impl Stream {
    pub fn read(reader: &mut BufReader<File>, target: u64) -> Result<Self> {
        let file_len = reader.get_ref().metadata().map_err(io)?.len();
        let mut magic = [0; 4];
        reader.read_exact(&mut magic).map_err(io)?;
        if &magic != b"fLaC" {
            return Err(Failure::Unsupported);
        }
        let mut header = [0; 4];
        reader.read_exact(&mut header).map_err(io)?;
        if header[0] & 127 != 0 || header[1..] != [0, 0, 34] {
            return Err(invalid("FLAC must begin with a 34-byte STREAMINFO"));
        }
        let mut info = [0; 34];
        reader.read_exact(&mut info).map_err(io)?;
        let minimum = u16::from_be_bytes([info[0], info[1]]);
        let block = u16::from_be_bytes([info[2], info[3]]);
        let packed = u64::from_be_bytes(info[10..18].try_into().map_err(|_| invalid("STREAMINFO size"))?);
        let rate = (packed >> 44) as u32;
        let channels = ((packed >> 41) & 7) as u8 + 1;
        let depth = ((packed >> 36) & 31) as u8 + 1;
        let total = packed & ((1u64 << 36) - 1);
        let min_bytes = u32::from_be_bytes([0, info[4], info[5], info[6]]);
        let max_bytes = u32::from_be_bytes([0, info[7], info[8], info[9]]);
        if minimum < 16 || block < minimum || rate == 0 || rate > 655350
            || (min_bytes != 0 && max_bytes != 0 && min_bytes > max_bytes) {
            return Err(invalid("invalid FLAC STREAMINFO limits"));
        }
        if minimum != block || !matches!(channels, 1 | 2) || !matches!(depth, 16 | 24) || total == 0 {
            return Err(Failure::Unsupported);
        }
        let mut point = None;
        let mut seen_seektable = false;
        while header[0] & 128 == 0 {
            reader.read_exact(&mut header).map_err(io)?;
            let kind = header[0] & 127;
            let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as u64;
            let position = reader.stream_position().map_err(io)?;
            let next = position.checked_add(length).ok_or_else(|| invalid("metadata size overflow"))?;
            if next > file_len {
                return Err(invalid("truncated FLAC metadata"));
            }
            if next > MAX_METADATA {
                return Err(Failure::Unsupported);
            }
            if kind == 0 || kind == 127 {
                return Err(invalid("duplicate STREAMINFO or invalid metadata type"));
            }
            if kind == 3 {
                if seen_seektable || length % 18 != 0 {
                    return Err(invalid("invalid FLAC SEEKTABLE"));
                }
                seen_seektable = true;
                let mut previous = None;
                let mut previous_offset = None;
                let mut placeholder = false;
                for _ in 0..length / 18 {
                    let mut entry = [0; 18];
                    reader.read_exact(&mut entry).map_err(io)?;
                    let sample = u64::from_be_bytes(entry[..8].try_into().map_err(|_| invalid("seek sample"))?);
                    let offset = u64::from_be_bytes(entry[8..16].try_into().map_err(|_| invalid("seek offset"))?);
                    let count = u16::from_be_bytes([entry[16], entry[17]]);
                    if sample == u64::MAX {
                        placeholder = true;
                        continue;
                    }
                    if placeholder || previous.is_some_and(|p| sample <= p)
                        || previous_offset.is_some_and(|p| offset <= p)
                        || sample >= total || sample % u64::from(block) != 0 || count == 0 || count > block {
                        return Err(invalid("invalid FLAC seek point ordering/geometry"));
                    }
                    previous = Some(sample);
                    previous_offset = Some(offset);
                    if sample <= target {
                        point = Some((sample, offset));
                    }
                }
            }
            reader.seek(SeekFrom::Start(next)).map_err(io)?;
        }
        let audio = reader.stream_position().map_err(io)?;
        if audio >= file_len {
            return Err(invalid("FLAC contains no audio frames"));
        }
        let seekpoint = match point {
            Some((sample, offset)) => {
                let absolute = audio.checked_add(offset).ok_or_else(|| invalid("seek offset overflow"))?;
                if absolute >= file_len {
                    return Err(invalid("FLAC seek point beyond file"));
                }
                Some((sample, absolute))
            }
            None => None,
        };
        Ok(Self { rate, channels, depth, total, block, audio, file_len, seekpoint })
    }

    pub fn write_info(&self, output: &mut impl Write, total: u64, min: u16, max: u16) -> Result<()> {
        let mut bytes = [0; 42];
        bytes[..8].copy_from_slice(b"fLaC\x80\0\0\x22");
        bytes[8..10].copy_from_slice(&min.to_be_bytes());
        bytes[10..12].copy_from_slice(&max.to_be_bytes());
        let packed = (u64::from(self.rate) << 44) | (u64::from(self.channels - 1) << 41)
            | (u64::from(self.depth - 1) << 36) | total;
        bytes[18..26].copy_from_slice(&packed.to_be_bytes());
        output.write_all(&bytes).map_err(io)
    }
}

pub(crate) struct Frame {
    pub sample: u64,
    pub block: u16,
    pub bytes: Vec<u8>,
    pub(crate) payload: usize,
    pub(crate) assignment: u8,
}
impl Frame {
    pub fn read(reader: &mut impl Read, stream: &Stream, first: bool) -> Result<Self> {
        let mut bits = Bits::new(reader);
        if bits.get(8)? != 255 {
            return Err(invalid("invalid FLAC frame sync"));
        }
        let sync = bits.get(8)?;
        if sync == 249 && first {
            return Err(Failure::Unsupported);
        }
        if sync != 248 {
            return Err(invalid("invalid FLAC frame sync/reserved bit"));
        }
        let block_code = bits.get(4)?;
        let rate_code = bits.get(4)?;
        let assignment = bits.get(4)? as u8;
        let depth_code = bits.get(3)?;
        if bits.get(1)? != 0 || block_code == 0 || rate_code == 15 || depth_code == 3 {
            return Err(invalid("reserved FLAC frame header field"));
        }
        let channels = match assignment {
            0..=7 => assignment + 1,
            8..=10 => 2,
            _ => return Err(invalid("reserved FLAC channel assignment")),
        };
        let depth = match depth_code {
            0 => stream.depth,
            1 => 8, 2 => 12, 4 => 16, 5 => 20, 6 => 24, 7 => 32,
            _ => return Err(invalid("invalid FLAC sample size")),
        };
        if channels != stream.channels || depth != stream.depth {
            return Err(invalid("frame format differs from STREAMINFO"));
        }
        let number = read_number(&mut bits)?;
        if number > 0x7fff_ffff {
            return Err(invalid("fixed FLAC frame number exceeds 31 bits"));
        }
        let block = match block_code {
            1 => 192,
            2..=5 => 576u32 << (block_code - 2),
            6 => bits.get(8)? + 1,
            7 => bits.get(16)? + 1,
            8..=15 => 256u32 << (block_code - 8),
            _ => return Err(invalid("invalid block code")),
        };
        if block > u32::from(stream.block) || block > u32::from(u16::MAX) {
            return Err(invalid("frame block exceeds STREAMINFO limits"));
        }
        let rate = match rate_code {
            0 => stream.rate,
            1 => 88200, 2 => 176400, 3 => 192000, 4 => 8000, 5 => 16000,
            6 => 22050, 7 => 24000, 8 => 32000, 9 => 44100, 10 => 48000, 11 => 96000,
            12 => bits.get(8)? * 1000,
            13 => bits.get(16)?,
            14 => bits.get(16)? * 10,
            _ => return Err(invalid("invalid rate code")),
        };
        if rate != stream.rate {
            return Err(invalid("frame sample rate differs from STREAMINFO"));
        }
        bits.get(8)?;
        if crc8(&bits.bytes) != 0 {
            return Err(invalid("FLAC frame header CRC8 mismatch"));
        }
        let payload = bits.bytes.len();
        for channel in 0..channels {
            let extra = (assignment == 8 && channel == 1)
                || (assignment == 9 && channel == 0) || (assignment == 10 && channel == 1);
            subframe(&mut bits, block, u32::from(depth) + u32::from(extra))?;
        }
        if bits.remaining != 0 && bits.get(bits.remaining)? != 0 {
            return Err(invalid("nonzero FLAC frame padding"));
        }
        bits.get(16)?;
        if crc16(&bits.bytes) != 0 {
            return Err(invalid("FLAC frame CRC16 mismatch"));
        }
        let sample = number.checked_mul(u64::from(stream.block)).ok_or_else(|| invalid("frame offset overflow"))?;
        if sample >= stream.total || sample + u64::from(block) > stream.total
            || (block != u32::from(stream.block) && sample + u64::from(block) != stream.total) {
            return Err(invalid("invalid fixed-block sample coverage"));
        }
        Ok(Self { sample, block: block as u16, bytes: bits.bytes, payload, assignment })
    }

    pub fn write(&self, output: &mut impl Write, sample: u64) -> Result<()> {
        let mut header = make_header(sample, self.block, self.assignment)?;
        let payload = &self.bytes[self.payload..self.bytes.len() - 2];
        let crc = crc16_extend(crc16(&header), payload);
        header.extend_from_slice(payload);
        header.extend_from_slice(&crc.to_be_bytes());
        output.write_all(&header).map_err(io)
    }
}

struct Bits<'a, R> {
    reader: &'a mut R,
    bytes: Vec<u8>,
    remaining: u32,
    byte: u8,
}
impl<'a, R: Read> Bits<'a, R> {
    fn new(reader: &'a mut R) -> Self {
        Self { reader, bytes: Vec::new(), remaining: 0, byte: 0 }
    }
    fn get(&mut self, mut count: u32) -> Result<u32> {
        if count > 32 {
            return Err(invalid("internal bit width exceeds 32"));
        }
        let mut value = 0u32;
        while count > 0 {
            if self.remaining == 0 {
                if self.bytes.len() == MAX_FRAME {
                    return Err(Failure::Unsupported);
                }
                let mut next = [0];
                self.reader.read_exact(&mut next).map_err(io)?;
                self.byte = next[0];
                self.bytes.push(self.byte);
                self.remaining = 8;
            }
            let take = count.min(self.remaining);
            self.remaining -= take;
            value = (value << take) | ((u32::from(self.byte) >> self.remaining) & ((1 << take) - 1));
            count -= take;
        }
        Ok(value)
    }
    fn skip(&mut self, mut count: u64) -> Result<()> {
        if count > (MAX_FRAME as u64) * 8 {
            return Err(Failure::Unsupported);
        }
        while count > 0 {
            let take = count.min(32) as u32;
            self.get(take)?;
            count -= u64::from(take);
        }
        Ok(())
    }
    fn unary(&mut self) -> Result<u32> {
        let mut count = 0u32;
        while self.get(1)? == 0 {
            count = count.checked_add(1).ok_or_else(|| invalid("unary overflow"))?;
        }
        Ok(count)
    }
}

fn read_number(bits: &mut Bits<'_, impl Read>) -> Result<u64> {
    let first = bits.get(8)? as u8;
    let leading = first.leading_ones();
    if leading == 0 {
        return Ok(u64::from(first));
    }
    if !(2..=7).contains(&leading) {
        return Err(invalid("invalid FLAC UTF-8 frame number"));
    }
    let mut number = u64::from(first & ((1 << (7 - leading)) - 1));
    for _ in 1..leading {
        let byte = bits.get(8)?;
        if byte & 192 != 128 {
            return Err(invalid("invalid FLAC number continuation"));
        }
        number = (number << 6) | u64::from(byte & 63);
    }
    let minimum = match leading { 2 => 1 << 7, 3 => 1 << 11, 4 => 1 << 16,
        5 => 1 << 21, 6 => 1 << 26, 7 => 1 << 31, _ => unreachable!() };
    if number < minimum {
        return Err(invalid("overlong FLAC frame number"));
    }
    Ok(number)
}

fn subframe(bits: &mut Bits<'_, impl Read>, block: u32, mut depth: u32) -> Result<()> {
    if bits.get(1)? != 0 {
        return Err(invalid("invalid subframe zero bit"));
    }
    let kind = bits.get(6)?;
    if bits.get(1)? != 0 {
        let wasted = bits.unary()?.checked_add(1).ok_or_else(|| invalid("wasted bits overflow"))?;
        if wasted >= depth {
            return Err(invalid("invalid wasted sample bits"));
        }
        depth -= wasted;
    }
    match kind {
        0 => bits.skip(u64::from(depth)),
        1 => bits.skip(u64::from(block) * u64::from(depth)),
        8..=12 | 32..=63 => {
            let order = if kind >= 32 { kind - 31 } else { kind - 8 };
            if order > block {
                return Err(invalid("predictor order exceeds block"));
            }
            bits.skip(u64::from(order) * u64::from(depth))?;
            if kind >= 32 {
                let precision = bits.get(4)? + 1;
                if precision == 16 {
                    return Err(invalid("invalid LPC precision"));
                }
                if bits.get(5)? >= 16 {
                    return Err(invalid("negative LPC quantization shift"));
                }
                bits.skip(u64::from(order) * u64::from(precision))?;
            }
            let method = bits.get(2)?;
            if method > 1 {
                return Err(invalid("reserved residual coding method"));
            }
            let partition_order = bits.get(4)?;
            let partitions = 1u32 << partition_order;
            if block % partitions != 0 || block / partitions < order {
                return Err(invalid("invalid residual partition geometry"));
            }
            let width = 4 + method;
            for partition in 0..partitions {
                let parameter = bits.get(width)?;
                let samples = block / partitions - if partition == 0 { order } else { 0 };
                if parameter == (1 << width) - 1 {
                    let raw = bits.get(5)?;
                    bits.skip(u64::from(samples) * u64::from(raw))?;
                } else {
                    for _ in 0..samples {
                        bits.unary()?;
                        bits.skip(u64::from(parameter))?;
                    }
                }
            }
            Ok(())
        }
        _ => Err(invalid("reserved FLAC subframe type")),
    }
}

pub(crate) fn make_header(sample: u64, block: u16, assignment: u8) -> Result<Vec<u8>> {
    if sample >= 1u64 << 36 || block == 0 {
        return Err(invalid("output FLAC header limits exceeded"));
    }
    let mut bytes = vec![255, 249, 112, assignment << 4]; // explicit 16-bit block length, inherited rate/depth
    encode_number(sample, &mut bytes);
    bytes.extend_from_slice(&(block - 1).to_be_bytes());
    bytes.push(crc8(&bytes));
    Ok(bytes)
}
fn encode_number(number: u64, bytes: &mut Vec<u8>) {
    if number < 128 {
        bytes.push(number as u8);
        return;
    }
    let count = if number < 1 << 11 { 2 } else if number < 1 << 16 { 3 }
        else if number < 1 << 21 { 4 } else if number < 1 << 26 { 5 }
        else if number < 1 << 31 { 6 } else { 7 };
    bytes.push(((0xffu32 << (8 - count)) as u8) | ((number >> (6 * (count - 1))) as u8));
    for index in (0..count - 1).rev() {
        bytes.push(128 | ((number >> (index * 6)) as u8 & 63));
    }
}

pub(crate) fn write_verbatim(output: &mut impl Write, stream: &Stream, sample: u64, block: u16, pcm: &[u8]) -> Result<()> {
    let width = usize::from(stream.depth / 8);
    let expected = usize::from(block).checked_mul(usize::from(stream.channels))
        .and_then(|n| n.checked_mul(width)).ok_or_else(|| invalid("PCM length overflow"))?;
    if pcm.len() != expected {
        return Err(invalid("boundary PCM length mismatch"));
    }
    let mut bytes = make_header(sample, block, stream.channels - 1)?;
    for channel in 0..usize::from(stream.channels) {
        bytes.push(2); // VERBATIM, no wasted bits
        for index in 0..usize::from(block) {
            let offset = (index * usize::from(stream.channels) + channel) * width;
            bytes.extend(pcm[offset..offset + width].iter().rev());
        }
    }
    let checksum = crc16(&bytes);
    bytes.extend_from_slice(&checksum.to_be_bytes());
    output.write_all(&bytes).map_err(io)
}

pub(super) fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in bytes {
        crc ^= byte;
        for _ in 0..8 { crc = if crc & 128 != 0 { (crc << 1) ^ 7 } else { crc << 1 }; }
    }
    crc
}
const fn crc_table() -> [u16; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = (index as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}
const CRC16: [u16; 256] = crc_table();
pub(crate) fn crc16(bytes: &[u8]) -> u16 { crc16_extend(0, bytes) }
pub(crate) fn crc16_extend(mut crc: u16, bytes: &[u8]) -> u16 {
    for byte in bytes { crc = (crc << 8) ^ CRC16[usize::from((crc >> 8) as u8 ^ byte)]; }
    crc
}
