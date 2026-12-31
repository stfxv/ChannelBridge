//! HAL buffer validation. Construct borrows only for the current callback.
pub(crate) const MAX_CALLBACK_FRAMES: u32 = channelbridge_audio::MAX_BLOCK as u32;
use crate::devices::Error;
use channelbridge_audio::Channel;
use channelbridge_hal_abi as hal_abi;
use channelbridge_hal_abi::AudioBuffer;
use channelbridge_hal_abi::AudioBufferList;
use channelbridge_hal_abi::StreamFormat;

pub struct CaptureLayout {
    channels: Box<[usize]>,
    total: usize,
    channel_index: [(usize, usize); 512],
    rate: f64,
}
impl CaptureLayout {
    /// Control-thread preparation. Native float32 client formats only; physical
    /// integer bit depth remains separate metadata and is converted by HAL.
    pub fn try_new(formats: &[StreamFormat]) -> Result<Self, Error> {
        let mut channels = Vec::new();
        let mut total = 0;
        let mut rate = None;
        for format in formats {
            let count = format.channels_per_frame as usize;
            if count == 0
                || count > 512
                || format.format_id != hal_abi::fourcc(b"lpcm")
                || format.bits_per_channel != 32
                || format.format_flags & 1 == 0
                || format.format_flags & 2 != 0
                || format.frames_per_packet != 1
                || !format.sample_rate.is_finite()
                || format.sample_rate <= 0.0
                || rate.is_some_and(|value| value != format.sample_rate)
            {
                return Err(Error::MalformedProperty);
            }
            rate = Some(format.sample_rate);
            if format.format_flags & 32 != 0 {
                if format.bytes_per_frame != 4 || format.bytes_per_packet != 4 {
                    return Err(Error::MalformedProperty);
                }
                channels.extend((0..count).map(|_| 1));
            } else {
                if format.bytes_per_frame != count as u32 * 4
                    || format.bytes_per_packet != count as u32 * 4
                {
                    return Err(Error::MalformedProperty);
                }
                channels.push(count);
            }
            total += count;
            if total > 512 {
                return Err(Error::MalformedProperty);
            }
        }
        let rate = rate.ok_or(Error::MalformedProperty)?;
        let mut channel_index = [(0, 0); 512];
        let mut channel = 0;
        for (buffer, &count) in channels.iter().enumerate() {
            for offset in 0..count {
                channel_index[channel] = (buffer, offset);
                channel += 1;
            }
        }
        Ok(Self {
            channel_index,
            channels: channels.into_boxed_slice(),
            total,
            rate,
        })
    }
    #[must_use]
    pub fn channels(&self) -> usize {
        self.total
    }
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.rate
    }
}

/// Checked descriptors. They are read again for each channel that is used, because a list can
/// have hundreds, and a callback uses two.
pub struct InputBuffers<'buffer> {
    list: *const AudioBufferList,
    layout: &'buffer CaptureLayout,
    frames: usize,
}

/// Read the count first; a zero-buffer C list may contain only its header and
/// must never be dereferenced as a Rust reference to the full 24-byte struct.
unsafe fn buffer_count(pointer: *const AudioBufferList) -> Result<usize, Error> {
    if pointer.is_null() {
        return Err(Error::MalformedProperty);
    }
    // SAFETY: caller guarantees at least a readable C list header.
    let count = unsafe { pointer.cast::<u32>().read_unaligned() } as usize;
    if count > 512 {
        return Err(Error::MalformedProperty);
    }
    Ok(count)
}
#[must_use]
unsafe fn descriptor(pointer: *const AudioBufferList, index: usize) -> AudioBuffer {
    // SAFETY: index is below the list count; 8-byte first-buffer offset and
    // 16-byte entries are compared with Apple's SDK by test_rust_abi.c.
    unsafe {
        pointer
            .cast::<u8>()
            .add(8)
            .cast::<AudioBuffer>()
            .add(index)
            .read_unaligned()
    }
}

impl<'buffer> InputBuffers<'buffer> {
    /// # Safety
    /// HAL supplies the complete descriptor list and readable native float32
    /// storage matching layout. Storage stays immutable and alive for 'buffer.
    pub unsafe fn from_raw(
        pointer: *const AudioBufferList,
        layout: &'buffer CaptureLayout,
    ) -> Result<Self, Error> {
        // SAFETY: The caller guarantees a live list header and descriptors for the
        // returned buffer lifetime.
        let count = unsafe { buffer_count(pointer)? };
        if count != layout.channels.len() {
            return Err(Error::MalformedProperty);
        }
        let mut result = Self {
            list: pointer,
            layout,
            frames: 0,
        };
        for index in 0..count {
            // SAFETY: buffer_count bounded index; the caller guarantees that many
            // readable descriptors.
            let buffer = unsafe { descriptor(pointer, index) };
            let channels = layout.channels[index];
            if buffer.channels as usize != channels
                || buffer.byte_size as usize % (channels * 4) != 0
            {
                return Err(Error::MalformedProperty);
            }
            let frames = buffer.byte_size as usize / (channels * 4);
            if frames > MAX_CALLBACK_FRAMES as usize || (index != 0 && frames != result.frames) {
                return Err(Error::MalformedProperty);
            }
            if index == 0 {
                result.frames = frames;
            }
            if frames != 0
                && (buffer.data.is_null() || (buffer.data as usize) % align_of::<f32>() != 0)
            {
                return Err(Error::MalformedProperty);
            }
        }
        Ok(result)
    }
    #[must_use]
    pub fn frames(&self) -> usize {
        self.frames
    }
    #[must_use]
    pub fn channels(&self) -> usize {
        self.layout.total
    }
    /// Returns `None` for a channel that the layout lacks.
    #[must_use]
    pub fn channel(&self, channel: usize) -> Option<Channel<'buffer>> {
        if channel >= self.layout.total {
            return None;
        }
        let (index, offset) = self.layout.channel_index[channel];
        let stride = self.layout.channels[index];
        if self.frames == 0 {
            return Channel::new(&[], stride);
        }
        // SAFETY: from_raw checked this many descriptors, and its caller keeps them readable.
        let buffer = unsafe { descriptor(self.list, index) };
        // SAFETY: from_raw checked the pointer and the size of the payload against the layout,
        // and its caller keeps the payload alive and unchanged for 'buffer.
        let samples =
            unsafe { std::slice::from_raw_parts(buffer.data.cast::<f32>(), self.frames * stride) };
        Channel::new(&samples[offset..], stride)
    }
}

/// # Safety
/// HAL supplies the complete list and unique writable payloads for this call.
/// Call before constructing input borrows, and never retain any payload pointer.
pub unsafe fn silence_outputs(pointer: *mut AudioBufferList) -> Result<(), Error> {
    if pointer.is_null() {
        return Ok(());
    }
    // SAFETY: The caller guarantees a live list header and descriptors throughout this call.
    let count = unsafe { buffer_count(pointer)? };
    for index in 0..count {
        // SAFETY: buffer_count bounded index; the caller guarantees that many readable descriptors.
        let buffer = unsafe { descriptor(pointer, index) };
        if buffer.byte_size as usize > 512 * MAX_CALLBACK_FRAMES as usize * 8 {
            return Err(Error::MalformedProperty);
        }
        if !buffer.data.is_null() {
            // SAFETY: caller grants writable byte_size bytes, bounded above.
            unsafe {
                buffer
                    .data
                    .cast::<u8>()
                    .write_bytes(0, buffer.byte_size as usize)
            };
        }
    }
    Ok(())
}

/// # Safety
/// HAL supplies the complete list and one unique writable interleaved stereo
/// float32 payload, alive for 'buffer. This device format was checked before Start.
pub unsafe fn stereo_output<'buffer>(
    pointer: *mut AudioBufferList,
) -> Result<&'buffer mut [[f32; 2]], Error> {
    // SAFETY: The caller guarantees a live list header and exclusive payload storage for the
    // returned borrow.
    if unsafe { buffer_count(pointer)? } != 1 {
        return Err(Error::MalformedProperty);
    }
    // SAFETY: The single-descriptor count was checked; the caller keeps that descriptor readable.
    let buffer = unsafe { descriptor(pointer, 0) };
    if buffer.channels != 2
        || buffer.byte_size % 8 != 0
        || buffer.byte_size > MAX_CALLBACK_FRAMES * 8
    {
        return Err(Error::MalformedProperty);
    }
    if buffer.byte_size == 0 {
        return Ok(&mut []);
    }
    if buffer.data.is_null() || (buffer.data as usize) % align_of::<f32>() != 0 {
        return Err(Error::MalformedProperty);
    }
    // SAFETY: caller supplies unique storage and the validated native format.
    Ok(unsafe {
        std::slice::from_raw_parts_mut(
            buffer.data.cast::<[f32; 2]>(),
            buffer.byte_size as usize / 8,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[repr(C)]
    struct TwoBuffers {
        count: u32,
        buffers: [AudioBuffer; 2],
    }
    fn format(channels: u32) -> StreamFormat {
        StreamFormat {
            sample_rate: 48_000.0,
            format_id: hal_abi::fourcc(b"lpcm"),
            format_flags: 9,
            bytes_per_packet: channels * 4,
            frames_per_packet: 1,
            bytes_per_frame: channels * 4,
            channels_per_frame: channels,
            bits_per_channel: 32,
            reserved: 0,
        }
    }
    #[test]
    fn multiple_streams_map_global_channels_and_reject_short_buffers() {
        let layout = CaptureLayout::try_new(&[format(2), format(1)])
            .expect("fixture formats are float32 PCM with matching positive sample rates");
        let mut first = [1_f32, 2.0, 3.0, 4.0];
        let mut second = [5_f32, 6.0];
        let mut list = TwoBuffers {
            count: 2,
            buffers: [
                AudioBuffer {
                    channels: 2,
                    byte_size: 16,
                    data: first.as_mut_ptr().cast(),
                },
                AudioBuffer {
                    channels: 1,
                    byte_size: 8,
                    data: second.as_mut_ptr().cast(),
                },
            ],
        };
        // SAFETY: native initialized descriptors and disjoint live float arrays.
        let input = unsafe { InputBuffers::from_raw((&list as *const TwoBuffers).cast(), &layout) }
            .expect("fixture descriptors match the layout and cover both live two-frame buffers");
        assert_eq!(input.frames(), 2);
        assert_eq!(input.channels(), 3);
        let samples = |channel| Some(input.channel(channel)?.iter().collect::<Vec<_>>());
        assert_eq!(samples(0), Some(vec![1.0, 3.0]));
        assert_eq!(samples(1), Some(vec![2.0, 4.0]));
        assert_eq!(samples(2), Some(vec![5.0, 6.0]));
        assert_eq!(samples(3), None);
        list.buffers[1].byte_size = 4;
        // SAFETY: readable descriptors; inconsistent frame counts reject early.
        assert!(
            // SAFETY: The repr(C) fixture owns both descriptors and all referenced
            // sample arrays for this borrow.
            unsafe { InputBuffers::from_raw((&list as *const TwoBuffers).cast(), &layout) }
                .is_err()
        );
    }
    #[test]
    fn zero_buffer_header_is_not_read_as_a_full_buffer_list() {
        let mut header = 0_u32;
        // SAFETY: count is zero; no bytes beyond the initialized count are read.
        assert!(unsafe { super::silence_outputs((&mut header as *mut u32).cast()) }.is_ok());
        // SAFETY: zero header is valid but cannot describe stereo output.
        assert!(unsafe { super::stereo_output((&mut header as *mut u32).cast()) }.is_err());
    }
}
