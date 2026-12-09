// Copyright 2024 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod event_queue;
pub mod ffmpeg;

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;

use enumn::N;
use event_queue::EventQueue;
use ffmpeg::avcodec::AvBuffer;
use ffmpeg::avcodec::AvBufferSource;
use ffmpeg::avcodec::AvCodec;
use ffmpeg::avcodec::AvCodecContext;
use ffmpeg::avcodec::AvCodecIterator;
use ffmpeg::avcodec::AvCodecOpenError;
use ffmpeg::avcodec::AvError;
use ffmpeg::avcodec::AvFrame;
use ffmpeg::avcodec::AvFrameError;
use ffmpeg::avcodec::AvPacket;
use ffmpeg::avcodec::AvPixelFormat;
use ffmpeg::avcodec::Dimensions;
use ffmpeg::avcodec::PlaneDescriptor;
use ffmpeg::avcodec::TryReceiveResult;
use ffmpeg::avcodec::AV_PIXEL_FORMAT_NV12;
use ffmpeg::avcodec::AV_PIXEL_FORMAT_YUV420P;
use ffmpeg::swscale::ConversionError;
use ffmpeg::swscale::SwConverter;
use ffmpeg::swscale::SwConverterCreationError;
use ffmpeg::AVERROR_EOF;
use ffmpeg::AVERROR_INVALIDDATA;
use nix::errno::Errno;
use thiserror::Error as ThisError;
use virtio_media::devices::video_decoder::StreamParams;
use virtio_media::devices::video_decoder::VideoDecoderBackend;
use virtio_media::devices::video_decoder::VideoDecoderBackendEvent;
use virtio_media::devices::video_decoder::VideoDecoderBackendSession;
use virtio_media::devices::video_decoder::VideoDecoderBufferBacking;
use virtio_media::devices::video_decoder::VideoDecoderSession;
use virtio_media::ioctl::IoctlResult;
use virtio_media::memfd::MemFdBuffer;
use virtio_media::memfd::MemFdMapping;
use virtio_media::v4l2r::bindings;
use virtio_media::v4l2r::ioctl::V4l2MplaneFormat;
use virtio_media::v4l2r::PixelFormat;
use virtio_media::v4l2r::QueueClass;
use virtio_media::v4l2r::QueueDirection;
use virtio_media::v4l2r::QueueType;
use virtio_media::v4l2r::Rect;

use crate::ffmpeg::AV_CODEC_CAP_DR1;

type BufferPlanesFmt = [bindings::v4l2_plane_pix_format; bindings::VIDEO_MAX_PLANES as usize];

impl AvBufferSource for MemFdMapping {
    fn as_ptr(&self) -> *const u8 {
        self.as_ref().as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.as_mut().as_mut_ptr()
    }

    fn len(&self) -> usize {
        self.size()
    }
}

pub struct FfmpegDecoderBuffer {
    // Plane backing memory, for MMAP buffers only.
    fds: Vec<MemFdBuffer>,
}

// TODO: technically this is a Mmap backing? For other buffer types we provide the backing
// externally...
impl VideoDecoderBufferBacking for FfmpegDecoderBuffer {
    fn new(_queue: QueueType, _index: u32, sizes: &[usize]) -> IoctlResult<Self>
    where
        Self: Sized,
    {
        let fds = sizes
            .iter()
            .map(|size| MemFdBuffer::new(*size as u64))
            .collect::<Result<_, _>>()
            .map_err(|_| libc::ENOMEM)?;

        Ok(Self { fds })
    }

    fn fd_for_plane(&self, plane_idx: usize) -> Option<BorrowedFd<'_>> {
        self.fds.get(plane_idx).map(|memfd| memfd.as_file().as_fd())
    }
}

#[derive(Debug, Default, PartialOrd, Ord, PartialEq, Eq, Clone, Copy, N)]
#[repr(u32)]
pub enum OutputFormat {
    #[default]
    H264 = PixelFormat::from_fourcc(b"H264").to_u32(),
    VP8 = PixelFormat::from_fourcc(b"VP80").to_u32(),
    VP9 = PixelFormat::from_fourcc(b"VP90").to_u32(),
    HEVC = PixelFormat::from_fourcc(b"HEVC").to_u32(),
}

const DEFAULT_INPUT_SIZEIMAGE: u32 = 4 * 1024 * 1024;
const MAX_INPUT_SIZEIMAGE: u32 = 16 * 1024 * 1024;
const MIN_CODED_DIMENSION: u32 = 2;
const MAX_CODED_DIMENSION: u32 = 4096;

fn clamp_coded_size(size: (u32, u32)) -> (u32, u32) {
    (
        size.0.clamp(MIN_CODED_DIMENSION, MAX_CODED_DIMENSION),
        size.1.clamp(MIN_CODED_DIMENSION, MAX_CODED_DIMENSION),
    )
}

impl OutputFormat {
    fn into_v4l2_pix_format(
        self,
        coded_size: (u32, u32),
        requested_sizeimage: u32,
    ) -> bindings::v4l2_pix_format_mplane {
        let sizeimage = requested_sizeimage.clamp(DEFAULT_INPUT_SIZEIMAGE, MAX_INPUT_SIZEIMAGE);

        let mut plane_fmt: BufferPlanesFmt = Default::default();
        plane_fmt[0] = bindings::v4l2_plane_pix_format {
            bytesperline: 0,
            sizeimage,
            reserved: Default::default(),
        };

        bindings::v4l2_pix_format_mplane {
            width: coded_size.0,
            height: coded_size.1,
            pixelformat: self as u32,
            plane_fmt,
            num_planes: 1,
            ..format_filler()
        }
    }
}

#[derive(Debug, PartialOrd, Ord, PartialEq, Eq, Clone, Copy, N)]
#[repr(u32)]
pub enum CaptureFormat {
    NV12 = PixelFormat::from_fourcc(b"NV12").to_u32(),
}

impl From<CaptureFormat> for AvPixelFormat {
    fn from(format: CaptureFormat) -> Self {
        AvPixelFormat(match format {
            CaptureFormat::NV12 => AV_PIXEL_FORMAT_NV12.into(),
        })
    }
}

impl CaptureFormat {
    /// Returns the shared byte stride for `CaptureFormat::NV12`.
    ///
    /// For odd widths (e.g. 175), NV12's luma plane needs `width` bytes per row while the
    /// interleaved UV chroma plane needs `((width + 1) / 2) * 2` bytes per row. Taking the max
    /// across both planes ensures `bytesperline`, `sizeimage`, `AvFrameBuilder::build_owned`, and
    /// guest consumers all agree on a single stride that fits both planes.
    fn nv12_stride(width: u32) -> usize {
        let av_format = AvPixelFormat::from(CaptureFormat::NV12);
        av_format
            .line_size(width, 0)
            .max(av_format.line_size(width, 1))
    }

    fn output_layout(
        self,
        coded_size: (u32, u32),
    ) -> (AvPixelFormat, [usize; 2], Vec<usize>, usize) {
        let av_format = AvPixelFormat::from(self);
        let strides = match self {
            CaptureFormat::NV12 => {
                let stride = Self::nv12_stride(coded_size.0);
                [stride, stride]
            }
        };
        let bytes_used = av_format.plane_sizes(
            // TODO: this works for NV12, but not for other formats...
            [strides[0] as u32, strides[1] as u32],
            coded_size.1,
        );
        let total_bytes_used: usize = bytes_used.iter().sum();
        (av_format, strides, bytes_used, total_bytes_used)
    }

    fn into_v4l2_pix_format(self, coded_size: (u32, u32)) -> bindings::v4l2_pix_format_mplane {
        let mut plane_fmt: BufferPlanesFmt = Default::default();

        let num_planes = match self {
            CaptureFormat::NV12 => {
                let (_, strides, _, total_bytes_used) = self.output_layout(coded_size);
                let plane = &mut plane_fmt[0];
                plane.bytesperline = strides[0] as u32;
                plane.sizeimage = total_bytes_used as u32;
                1
            }
        };

        bindings::v4l2_pix_format_mplane {
            width: coded_size.0,
            height: coded_size.1,
            pixelformat: self as u32,
            plane_fmt,
            num_planes,
            ..format_filler()
        }
    }
}

enum FfmpegDecoderJob {
    Decode {
        /// Ffmpeg packet containing the input data.
        ///
        /// TODO: we can probably avoid the copy by keeping the input, mapping it, and using the
        /// mapping as the source of the AvPacket?
        packet: AvPacket<'static>,
        /// Index of the input buffer from which the input was received.
        input_index: u32,
    },
    Drain,
}

/// State for a session that is actively decoding.
struct DecodingContext {
    /// FIFO of input buffers waiting to be submitted.
    jobs: VecDeque<FfmpegDecoderJob>,
    /// Decoder context, dependent on the input format.
    av_context: AvCodecContext,
    /// Converter from the current AVCodec output format to the format expected by the client.
    converter: SwConverter,
    /// Dimensions `converter` was configured for.
    converter_dims: (u32, u32),
    /// Source `AVPixelFormat` `converter` was configured for.
    converter_pix_fmt: ffmpeg::ffi::AVPixelFormat,
    /// Set when the decoder is ready to accept CAPTURE buffers.
    accepting_output_buffers: bool,
    /// Latest `AvFrame` received from ffmpeg.
    avframe: Option<AvFrame>,
    /// Whether the context is currently draining.
    drain_state: DrainState,
}

#[derive(Debug, ThisError)]
pub enum NewDecodingContextError {
    #[error("cannot create decoder: {0}")]
    DecoderCreation(#[from] AvCodecOpenError),
    #[error("cannot create sw decoder: {0}")]
    SwConverter(#[from] SwConverterCreationError),
}

impl DecodingContext {
    /// Build a new decoding context for `codec`.
    fn new(
        codec: AvCodec,
        output_format: CaptureFormat,
        coded_size: (u32, u32),
        thread_count: u32,
    ) -> Result<Self, NewDecodingContextError> {
        let av_context = codec.build_decoder().and_then(|mut b| {
            b.set_initial_format(coded_size, AV_PIXEL_FORMAT_YUV420P);
            b.set_thread_count(thread_count);
            b.set_apply_cropping(false);
            b.build()
        })?;

        let (converter_dims, converter_pix_fmt) = {
            let avcontext = av_context.as_ref();
            (
                (avcontext.width as u32, avcontext.height as u32),
                avcontext.pix_fmt,
            )
        };
        let converter = Self::create_converter(
            converter_dims.0,
            converter_dims.1,
            converter_pix_fmt,
            output_format,
        )?;

        Ok(DecodingContext {
            jobs: Default::default(),
            av_context,
            // We accept CAPTURE buffers tentatively, as the client might know the stream format.
            accepting_output_buffers: true,
            converter,
            converter_dims,
            converter_pix_fmt,
            avframe: None,
            drain_state: DrainState::None,
        })
    }

    fn create_converter(
        width: u32,
        height: u32,
        src_pix_fmt: ffmpeg::ffi::AVPixelFormat,
        output_format: CaptureFormat,
    ) -> Result<SwConverter, SwConverterCreationError> {
        let dst_pix_fmt: AvPixelFormat = output_format.into();
        // Normalize deprecated full-range YUVJ420P to YUV420P here (rather than inside the generic
        // `SwConverter`) so libswscale performs a bit-exact plane copy / UV interleave into NV12
        // without compressing full-range luma samples.
        let sws_src_pix_fmt = if src_pix_fmt == ffmpeg::ffi::AVPixelFormat_AV_PIX_FMT_YUVJ420P
            && matches!(output_format, CaptureFormat::NV12)
        {
            ffmpeg::ffi::AVPixelFormat_AV_PIX_FMT_YUV420P
        } else {
            src_pix_fmt
        };
        log::info!(
            "creating SW converter from {}x{} {} (sws {}) to {:?}",
            width,
            height,
            src_pix_fmt,
            sws_src_pix_fmt,
            dst_pix_fmt
        );

        SwConverter::new_with_sws_src_format(
            width as usize,
            height as usize,
            src_pix_fmt,
            sws_src_pix_fmt,
            dst_pix_fmt.0,
        )
    }

    /// Recreate the frame converter whenever the decoded frame's dimensions or pixel format
    /// changed (for example 10-bit `YUV420P10LE` or full-range `YUVJ420P` at the same coded size).
    fn ensure_converter(
        &mut self,
        width: u32,
        height: u32,
        src_pix_fmt: ffmpeg::ffi::AVPixelFormat,
        output_format: CaptureFormat,
    ) -> Result<(), SwConverterCreationError> {
        if self.converter_dims != (width, height) || self.converter_pix_fmt != src_pix_fmt {
            self.converter = Self::create_converter(width, height, src_pix_fmt, output_format)?;
            self.converter_dims = (width, height);
            self.converter_pix_fmt = src_pix_fmt;
        }

        Ok(())
    }
}

/// An output frame ready to be decoded into.
struct AvailableOutputFrame {
    /// V4L2 buffer index for this frame.
    index: u32,
    /// CPU mappings for all the planes.
    planes: Vec<MemFdMapping>,
}

#[derive(Debug, PartialEq, Eq)]
enum DrainState {
    /// No drain at the moment.
    None,
    /// Drain has started, we are waiting for all input to be processed.
    Initiated,
    /// Ffmpeg has been flushed, we are waiting for a frame to signal with the LAST flag.
    AwaitingFinalFrame,
}

pub struct FfmpegDecoderSession {
    /// Input format currently exposed to the client. This can be changed until the first buffer is
    /// queued on the OUTPUT queue.
    input_format: (OutputFormat, AvCodec),
    /// Requested/effective sizeimage for OUTPUT bitstream buffers.
    input_sizeimage: u32,
    /// Output format currently exposed to the client.
    output_format: CaptureFormat,
    /// Coded size set for CAPTURE buffers, synced with `stream_params.coded_size`.
    coded_size: (u32, u32),
    /// Current stream parameters (initially from `S_FMT(OUTPUT)` or default, updated on DRC).
    stream_params: StreamParams,

    /// Initialize once the input codec has been determined.
    context: Option<DecodingContext>,

    /// Number of libavcodec decoding threads configured for this session.
    thread_count: u32,

    /// Set once the initial `StreamFormatChanged` event has been emitted for the decoded stream.
    /// Ensures V4L2 clients always receive the initial resolution-change event even when the
    /// decoded resolution matches the default `stream_params` or `S_FMT(OUTPUT)` hint.
    initial_format_emitted: bool,

    /// Set if `drain()` was requested before any input buffer initialized `context`.
    pending_empty_drain: bool,
    /// Number of CAPTURE buffers currently allocated via `REQBUFS`.
    num_output_buffers: u32,
    /// FIFO of output frames we can decode into.
    available_output_frames: VecDeque<AvailableOutputFrame>,

    /// FIFO of decoder events waiting to be dequeued.
    events: EventQueue<VideoDecoderBackendEvent>,
}

#[derive(Debug, ThisError)]
enum TrySendInputError {
    #[error("decoder context has not been created yet")]
    NoContext,
    #[error("error while sending input packet to libavcodec: {0}")]
    AvError(#[from] AvError),
    #[error("error while queueing input buffer done event: {0}")]
    EventQueue(Errno),
}

#[derive(Debug, ThisError)]
enum TryReceiveFrameError {
    #[error("decoder context has not been created yet")]
    // TODO: get the context in a caller method so we can deduplicate? Or better, set the context
    // as part of the state of the decoder?
    NoContext,
    #[error("cannot create AvFrame")]
    CannotCreateAvFrame(#[from] AvFrameError),
    #[error("decoding error: {0}")]
    DecodingError(AvError),
    #[error("error while queueing input completed event: {0}")]
    EventQueue(Errno),
    #[error("error while creating SW converter: {0}")]
    SwConverter(#[from] SwConverterCreationError),
    #[error("drain operation failed")]
    DrainFailed,
}

#[derive(Debug, ThisError)]
enum TryOutputFrameError {
    #[error("decoder context has not been created yet")]
    NoContext,
    #[error("error while creating output AvFrame")]
    AvFrame(#[from] AvFrameError),
    #[error("error while queueing frame decoded event: {0}")]
    EventQueue(Errno),
    #[error("not enough planes in target frame")]
    NotEnoughPlanes,
    #[error("error while building AvFrame: {0}")]
    CannotBuild(AvFrameError),
    #[error("error while converting frame: {0}")]
    ConversionError(ConversionError),
}

#[derive(Debug, ThisError)]
enum TryDecodeError {
    #[error("error while sending input: {0}")]
    SendInput(#[from] TrySendInputError),
    #[error("error while receiving frame: {0}")]
    ReceiveFrame(#[from] TryReceiveFrameError),
    #[error("error while outputing decoded frame: {0}")]
    OutputFrame(#[from] TryOutputFrameError),
}

impl FfmpegDecoderSession {
    /// Whether `TRY_FMT`/`S_FMT(OUTPUT)` may still update the initial coded size hint.
    ///
    /// Once a decoder context has been created, the initial `StreamFormatChanged` event has been
    /// emitted, or CAPTURE buffers have been allocated/queued, stream dimensions are owned by the
    /// bitstream and updated via DRC in `try_receive_frame()`.
    fn can_update_coded_size_hint(&self) -> bool {
        self.context.is_none()
            && !self.initial_format_emitted
            && self.num_output_buffers == 0
            && self.available_output_frames.is_empty()
    }

    /// Try to run the next input job, if any.
    ///
    /// Returns `true` if the next job has been submitted, `false` if it could not be, either
    /// because all pending work has already been queued or because the codec could not accept more
    /// input at the moment.
    fn try_send_input_job(&mut self) -> Result<bool, TrySendInputError> {
        let context = self.context.as_mut().ok_or(TrySendInputError::NoContext)?;
        if context.drain_state != DrainState::None {
            return Ok(false);
        }

        let next_job = match context.jobs.pop_front() {
            None => return Ok(false),
            Some(job) => job,
        };

        match &next_job {
            FfmpegDecoderJob::Decode {
                packet,
                input_index,
            } => {
                let input_consumed = match context.av_context.try_send_packet(packet) {
                    Ok(res) => Ok(res),
                    // This could happen if we attempt to submit data while flushing.
                    Err(AvError(AVERROR_EOF)) => Ok(false),
                    // If we got invalid data, keep going in hope that we will catch a valid state later.
                    Err(AvError(AVERROR_INVALIDDATA)) => {
                        log::warn!("try_send_input: invalid data in stream, ignoring...");
                        Ok(true)
                    }
                    Err(e) => Err(TrySendInputError::from(e)),
                }?;

                // If the input job has been rejected, push it back. Otherwise, signal the input buffer can
                // be reused.
                match input_consumed {
                    false => context.jobs.push_front(next_job),
                    true => self
                        .events
                        .queue_event(VideoDecoderBackendEvent::InputBufferDone {
                            buffer_id: *input_index,
                            error: 0,
                        })
                        .map_err(TrySendInputError::EventQueue)?,
                }

                Ok(input_consumed)
            }
            FfmpegDecoderJob::Drain => {
                log::debug!("drain initiated");
                // Just set the state as draining for now. We will send the actual flush command
                // when `try_receive_frame` returns `TryAgain`. This should probably not be
                // necessary but we sometimes miss the last frame if we send the flush command to
                // libavcodec earlier (which looks like a bug with libavcodec but needs to be
                // confirmed).
                context.drain_state = DrainState::Initiated;
                Ok(true)
            }
        }
    }

    /// Try to receive a frame from the context and return it if it worked.
    fn try_receive_frame(&mut self) -> Result<bool, TryReceiveFrameError> {
        let context = self
            .context
            .as_mut()
            .ok_or(TryReceiveFrameError::NoContext)?;
        let mut avframe = match context.avframe {
            // We already have a frame waiting. Wait until it is sent to process the next one.
            Some(_) => return Ok(false),
            None => AvFrame::new()?,
        };

        match context.av_context.try_receive_frame(&mut avframe) {
            Ok(TryReceiveResult::Received) => {
                // Now check whether the resolution or visible crop of the stream has changed.
                let new_coded_size = (avframe.width.max(0) as u32, avframe.height.max(0) as u32);
                let new_visible_rect = compute_visible_rect(
                    avframe.width,
                    avframe.height,
                    avframe.crop_left,
                    avframe.crop_top,
                    avframe.crop_right,
                    avframe.crop_bottom,
                );

                // Ensure the SW converter matches the decoded frame's actual size and pixel format
                // (e.g. 10-bit YUV420P10LE or full-range YUVJ420P even when coded_size matches).
                context.ensure_converter(
                    new_coded_size.0,
                    new_coded_size.1,
                    avframe.format,
                    self.output_format,
                )?;

                if !self.initial_format_emitted
                    || new_coded_size != self.stream_params.coded_size
                    || new_visible_rect != self.stream_params.visible_rect
                {
                    log::info!(
                        "new resolution detected in stream: {:?} -> {:?} (visible {:?} -> {:?})",
                        self.stream_params.coded_size,
                        new_coded_size,
                        self.stream_params.visible_rect,
                        new_visible_rect
                    );
                    self.initial_format_emitted = true;
                    self.stream_params.coded_size = new_coded_size;
                    self.stream_params.visible_rect = new_visible_rect;
                    self.coded_size = new_coded_size;

                    // TODO: change decoding state to awaiting buffers and reject output buffers
                    // until the format has been confirmed somehow? IOW we need the decoder to
                    // confirm it has acknowledged our format change before we can accept new
                    // buffers.
                    //
                    // TODO: 07/23: decoder state, check how the crosvm decoder adapter handles
                    // resolution change?

                    self.available_output_frames.clear();
                    context.accepting_output_buffers = false;

                    self.events
                        .queue_event(VideoDecoderBackendEvent::StreamFormatChanged)
                        .map_err(TryReceiveFrameError::EventQueue)?;
                }

                context.avframe = Some(avframe);

                Ok(true)
            }
            Ok(TryReceiveResult::TryAgain) => {
                // Start flushing. `try_receive_frame` will return `FlushCompleted` when the
                // flush is completed. `TryAgain` will not be returned again until the flush is
                // completed.
                if context.drain_state == DrainState::Initiated {
                    match context.av_context.flush_decoder() {
                        // Call ourselves again so we can process the flush.
                        Ok(()) => self.try_receive_frame(),
                        Err(AvError(AVERROR_EOF)) => {
                            context.drain_state = DrainState::AwaitingFinalFrame;
                            Ok(true)
                        }
                        Err(_) => {
                            context.drain_state = DrainState::None;
                            Err(TryReceiveFrameError::DrainFailed)
                        }
                    }
                } else {
                    Ok(false)
                }
            }
            Ok(TryReceiveResult::FlushCompleted) => {
                if context.drain_state == DrainState::Initiated {
                    log::debug!(
                        "decoder drain completed ; waiting for frame to send with the LAST flag"
                    );
                    context.drain_state = DrainState::AwaitingFinalFrame;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            // If we got invalid data, keep going in hope that we will catch a valid state later.
            Err(AvError(AVERROR_INVALIDDATA)) => {
                log::warn!("try_receive_frame: invalid data in stream, ignoring...");
                Ok(true)
            }
            Err(av_err) => Err(TryReceiveFrameError::DecodingError(av_err)),
        }
    }

    /// Try to output the currently decoded frame in [`DecodingContext::avframe`] into a client's output
    /// buffer.
    fn try_output_frame(&mut self) -> Result<bool, TryOutputFrameError> {
        let context = self
            .context
            .as_mut()
            .ok_or(TryOutputFrameError::NoContext)?;
        let Some(buffer_id) = self.available_output_frames.front().map(|f| f.index) else {
            return Ok(false);
        };

        // Special case: if we are at the end of draining, send an empty frame with the LAST flag
        // set.
        if context.drain_state == DrainState::AwaitingFinalFrame {
            // ... but only if all the pending frames have been outputted.
            if context.avframe.is_some() {
                return Ok(false);
            }

            log::debug!("sending frame with LAST flag to signal end of drain");
            self.available_output_frames.pop_front();
            context.drain_state = DrainState::None;
            // Reset libavcodec out of EOF state so subsequent packets after V4L2_DEC_CMD_START
            // are accepted without requiring STREAMOFF(OUTPUT).
            // Note: `avcodec_flush_buffers()` drops all DPB reference pictures, so resuming via
            // `V4L2_DEC_CMD_START` after a drain requires the subsequent bitstream segment to
            // begin at an IDR / keyframe rather than referencing pre-drain pictures.
            context.av_context.reset();

            self.events
                .queue_event(VideoDecoderBackendEvent::FrameCompleted {
                    buffer_id,
                    timestamp: bindings::timeval {
                        tv_sec: 0,
                        tv_usec: 0,
                    },
                    bytes_used: vec![],
                    is_last: true,
                })
                .map_err(TryOutputFrameError::EventQueue)?;

            return Ok(true);
        }

        let DecodingContext {
            avframe, converter, ..
        } = context;
        let Some(avframe_ref) = avframe.as_ref() else {
            return Ok(false);
        };

        let (av_format, strides, bytes_used, total_bytes_used) =
            self.output_format.output_layout(self.coded_size);
        // Build an AvFrame for the output frame.
        // TODO: we need to handle stride, and more complex output frame formats.
        let mut dst_avframe = {
            let mut builder = AvFrame::builder()?;
            builder.set_dimensions(Dimensions {
                width: self.coded_size.0,
                height: self.coded_size.1,
            })?;
            builder.set_format(av_format)?;

            let planes = [
                PlaneDescriptor {
                    buffer_index: 0,
                    offset: 0,
                    stride: strides[0],
                },
                PlaneDescriptor {
                    buffer_index: 0,
                    offset: bytes_used[0],
                    stride: strides[1],
                },
            ];

            let mut output_frame = self.available_output_frames.pop_front().unwrap();
            let av_buffer = AvBuffer::new(output_frame.planes.remove(0))
                .ok_or(TryOutputFrameError::NotEnoughPlanes)?;
            builder
                .build_owned([av_buffer], planes)
                .map_err(TryOutputFrameError::CannotBuild)?
        };

        let timestamp = bindings::timeval {
            tv_sec: avframe_ref.pts / 1_000_000,
            tv_usec: avframe_ref.pts % 1_000_000,
        };
        let convert_res = converter.convert(avframe_ref, &mut dst_avframe);
        // Clear `avframe` unconditionally once conversion has been attempted:
        // - on conversion failure, avoids repeatedly popping/leaking subsequent CAPTURE buffers
        //   against the same unconvertible frame;
        // - on success, matches `EventQueue::queue_event`'s push-before-signal semantics so a
        //   subsequent `eventfd` error cannot re-output the same frame.
        *avframe = None;
        convert_res.map_err(TryOutputFrameError::ConversionError)?;

        self.events
            .queue_event(VideoDecoderBackendEvent::FrameCompleted {
                buffer_id,
                timestamp,
                bytes_used: vec![total_bytes_used as u32],
                is_last: false,
            })
            .map_err(TryOutputFrameError::EventQueue)?;

        Ok(true)
    }

    /// If `drain()` was requested before any input initialized `context`, signal an empty
    /// `LAST` frame as soon as an output buffer is available.
    fn try_complete_empty_drain(&mut self) -> Result<bool, Errno> {
        if !self.pending_empty_drain {
            return Ok(false);
        }

        let Some(output_frame) = self.available_output_frames.pop_front() else {
            return Ok(false);
        };

        log::debug!("sending frame with LAST flag to signal end of empty drain");
        if let Err(e) = self
            .events
            .queue_event(VideoDecoderBackendEvent::FrameCompleted {
                buffer_id: output_frame.index,
                timestamp: bindings::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                bytes_used: vec![],
                is_last: true,
            })
        {
            self.available_output_frames.push_front(output_frame);
            return Err(e);
        }

        self.pending_empty_drain = false;
        Ok(true)
    }

    /// Try to make progress with decoding.
    fn try_decode(&mut self) -> Result<(), TryDecodeError> {
        if self.context.is_none() {
            return Ok(());
        }

        while self.try_output_frame()? || self.try_receive_frame()? || self.try_send_input_job()? {}

        Ok(())
    }
}

impl VideoDecoderBackendSession for FfmpegDecoderSession {
    type BufferStorage = FfmpegDecoderBuffer;

    fn decode(
        &mut self,
        input: &Self::BufferStorage,
        index: u32,
        timestamp: bindings::timeval,
        bytes_used: u32,
    ) -> IoctlResult<()> {
        let mut f = input.fds.first().ok_or(libc::EINVAL)?.as_file();
        let backing_len = f.metadata().map_err(|_| libc::EIO)?.len();
        if bytes_used == 0
            || bytes_used > MAX_INPUT_SIZEIMAGE
            || u64::from(bytes_used) > backing_len
        {
            return Err(libc::EINVAL);
        }

        // Allocate `AV_INPUT_BUFFER_PADDING_SIZE` trailing zero bytes as required by FFmpeg's
        // `AVPacket.data` contract so optimized bitstream readers never over-read heap memory.
        let payload_len = bytes_used as usize;
        let padding = ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
        let mut input_data = vec![0u8; payload_len + padding];
        f.seek(SeekFrom::Start(0)).map_err(|_| libc::EIO)?;
        f.read_exact(&mut input_data[..payload_len])
            .map_err(|_| libc::EIO)?;
        // The input format is decided at the time the first input buffer is queued, so this is
        // when we create our context.
        // Ensure we are in decoding state, and switch to it if we aren't.
        let context = match &mut self.context {
            Some(context) => context,
            None => {
                let codec = self.input_format.1;

                let context = DecodingContext::new(
                    codec,
                    self.output_format,
                    self.stream_params.coded_size,
                    self.thread_count,
                )
                .map_err(|_| libc::ENODEV)?;

                let avcontext = context.av_context.as_ref();
                log::info!(
                    "starting decoding {} at resolution {}x{} (AVContext pix_fmt {}) for output format {:?}",
                    codec.name(),
                    avcontext.width,
                    avcontext.height,
                    avcontext.pix_fmt,
                    self.output_format
                );

                self.context.get_or_insert(context)
            }
        };

        // Preserve any pending empty drain that arrived before the first input by enqueuing it
        // ahead of this packet so the empty LAST marker is not silently lost.
        if self.pending_empty_drain {
            self.pending_empty_drain = false;
            context.jobs.push_back(FfmpegDecoderJob::Drain);
        }

        #[allow(clippy::unnecessary_cast)]
        let timestamp =
            (timestamp.tv_sec as i64).wrapping_mul(1_000_000) + (timestamp.tv_usec as i64);

        let avbuffer = AvBuffer::new(input_data).ok_or(libc::ENOMEM)?;
        let avpacket =
            AvPacket::new_owned_with_size(timestamp, avbuffer, payload_len).ok_or(libc::EINVAL)?;

        context.jobs.push_back(FfmpegDecoderJob::Decode {
            packet: avpacket,
            input_index: index,
        });

        self.try_decode().map_err(|e| {
            log::warn!("while decoding: {:#}", e);
            libc::EINVAL
        })
    }

    fn use_as_output(&mut self, index: u32, backing: &mut Self::BufferStorage) -> IoctlResult<()> {
        // Silently ignore buffers if we are not ready to accept them yet.
        if !self
            .context
            .as_ref()
            .map(|c| c.accepting_output_buffers)
            .unwrap_or(true)
        {
            return Ok(());
        }

        let planes: Vec<_> = backing
            .fds
            .iter()
            .map(|fd| fd.mmap())
            .collect::<Result<_, _>>()
            .map_err(|_| libc::ENOMEM)?;

        // Reject plane-less or undersized CAPTURE buffers at ingress so an immutable invalid
        // buffer cannot remain stuck at `available_output_frames.front()` and wedge `try_decode()`.
        let (_, _, _, required_size) = self.output_format.output_layout(self.coded_size);
        let plane_len = planes.first().ok_or(libc::EINVAL)?.size();
        if plane_len < required_size {
            return Err(libc::EINVAL);
        }

        self.available_output_frames
            .push_back(AvailableOutputFrame { index, planes });

        // Once the CAPTURE buffer has been accepted into `available_output_frames`, do not fail
        // QBUF if asynchronous decode/drain progression reports an error — log and return Ok(()).
        if self.context.is_none() {
            if let Err(e) = self.try_complete_empty_drain() {
                log::warn!("while completing empty drain on CAPTURE QBUF: {}", e);
            }
            return Ok(());
        }

        if let Err(e) = self.try_decode() {
            log::warn!("while outputting buffered frame: {:#}", e);
        }
        Ok(())
    }

    fn drain(&mut self) -> IoctlResult<()> {
        let context = match &mut self.context {
            Some(context) => context,
            // If no input has been decoded yet, emit an empty LAST frame once an output buffer
            // is available so empty-stream EOS sequences complete cleanly.
            None => {
                self.pending_empty_drain = true;
                self.try_complete_empty_drain().map_err(|_| libc::EIO)?;
                return Ok(());
            }
        };

        log::debug!("enqueuing drain request");
        context.jobs.push_back(FfmpegDecoderJob::Drain);
        self.try_decode().map_err(|e| {
            log::warn!("while draining: {:#}", e);
            libc::EINVAL
        })
    }

    fn clear_output_buffers(&mut self) -> IoctlResult<()> {
        self.available_output_frames.clear();
        self.events
            .retain(|event| !matches!(event, VideoDecoderBackendEvent::FrameCompleted { .. }));
        // We keep `self.context.avframe` as it is likely a DRC frame waiting for its new buffers.

        Ok(())
    }

    fn next_event(&mut self) -> Option<VideoDecoderBackendEvent> {
        self.events.dequeue_event()
    }

    fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
        Some(self.events.as_fd())
    }

    fn current_format(&self, direction: QueueDirection) -> V4l2MplaneFormat {
        match direction {
            QueueDirection::Output => {
                let pix_mp = self
                    .input_format
                    .0
                    .into_v4l2_pix_format(self.stream_params.coded_size, self.input_sizeimage);

                V4l2MplaneFormat::from((direction, pix_mp))
            }
            QueueDirection::Capture => {
                let pix_mp = self.output_format.into_v4l2_pix_format(self.coded_size);

                V4l2MplaneFormat::from((direction, pix_mp))
            }
        }
    }

    fn stream_params(&self) -> StreamParams {
        self.stream_params.clone()
    }

    fn streaming_state(&mut self, direction: QueueDirection, streaming: bool) {
        match (direction, streaming) {
            (QueueDirection::Output, false) => {
                if let Some(context) = &mut self.context {
                    context.jobs.clear();
                    context.avframe = None;
                    context.drain_state = DrainState::None;
                    context.av_context.reset();
                }
                self.pending_empty_drain = false;
                self.events.retain(|event| {
                    !matches!(event, VideoDecoderBackendEvent::InputBufferDone { .. })
                });
            }
            (QueueDirection::Capture, true) => {
                if let Some(context) = &mut self.context {
                    context.accepting_output_buffers = true;
                }
            }
            _ => {}
        }
    }

    fn buffers_allocated(&mut self, direction: QueueDirection, num_buffers: u32) {
        if direction == QueueDirection::Capture {
            self.num_output_buffers = num_buffers;
        }
    }
}

pub struct FfmpegDecoder {
    codecs: BTreeMap<OutputFormat, AvCodec>,
    thread_count: u32,
}

impl FfmpegDecoder {
    /// Create a new single-threaded ffmpeg decoder backend instance.
    ///
    /// Defaults to `1` thread so libavcodec does not buffer multiple frames in flight before
    /// emitting the initial `StreamFormatChanged` event, keeping standard 1-in-1-out V4L2 clients
    /// from stalling. Call [`Self::with_thread_count`] to opt into multi-threaded decoding.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::with_thread_count(1)
    }

    /// Create a new ffmpeg decoder backend instance with an explicit libavcodec thread count.
    ///
    /// Values are clamped to at least `1`. Setting `thread_count > 1` enables libavcodec
    /// frame-level multithreading, which improves throughput at the cost of buffering up to
    /// `thread_count - 1` frames in flight before the first frame (and initial
    /// `StreamFormatChanged` event) is produced.
    pub fn with_thread_count(thread_count: u32) -> Self {
        // Find all the decoders supported by libav and store them.
        let codecs = AvCodecIterator::new()
            .filter_map(|codec| {
                if !codec.is_decoder() {
                    return None;
                }

                let codec_name = codec.name();

                // Only keep processing the decoders we are interested in.
                let format = match codec_name {
                    "h264" => OutputFormat::H264,
                    "hevc" => OutputFormat::HEVC,
                    "vp8" => OutputFormat::VP8,
                    "vp9" => OutputFormat::VP9,
                    _ => return None,
                };

                // We require custom buffer allocators, so ignore codecs that are not capable of
                // using them.
                if codec.capabilities() & AV_CODEC_CAP_DR1 == 0 {
                    log::info!(
                        "Skipping codec {} due to lack of DR1 capability.",
                        codec_name
                    );
                    return None;
                }

                Some((format, codec))
            })
            .collect();

        Self {
            codecs,
            thread_count: thread_count.max(1),
        }
    }
}

const SUPPORTED_OUTPUT_FORMATS: [CaptureFormat; 1] = [CaptureFormat::NV12];

/// Returns a format with its invariant fields filled as expected.
fn format_filler() -> bindings::v4l2_pix_format_mplane {
    bindings::v4l2_pix_format_mplane {
        field: bindings::v4l2_field_V4L2_FIELD_NONE,
        flags: 0,
        colorspace: bindings::v4l2_colorspace_V4L2_COLORSPACE_DEFAULT,
        __bindgen_anon_1: bindings::v4l2_pix_format_mplane__bindgen_ty_1 {
            ycbcr_enc: bindings::v4l2_ycbcr_encoding_V4L2_YCBCR_ENC_DEFAULT as u8,
        },
        quantization: bindings::v4l2_quantization_V4L2_QUANTIZATION_DEFAULT as u8,
        xfer_func: bindings::v4l2_xfer_func_V4L2_XFER_FUNC_DEFAULT as u8,
        ..Default::default()
    }
}

impl VideoDecoderBackend for FfmpegDecoder {
    type Session = FfmpegDecoderSession;

    fn new_session(&mut self, _id: u32) -> IoctlResult<Self::Session> {
        const DEFAULT_CODED_SIZE: (u32, u32) = (320, 240);

        let input_format = self
            .codecs
            .iter()
            .map(|(k, v)| (*k, *v))
            .next()
            .ok_or(libc::ENODEV)?;

        Ok(FfmpegDecoderSession {
            input_format,
            input_sizeimage: DEFAULT_INPUT_SIZEIMAGE,
            output_format: SUPPORTED_OUTPUT_FORMATS
                .iter()
                .copied()
                .next()
                .unwrap_or(CaptureFormat::NV12),
            context: None,
            thread_count: self.thread_count,
            initial_format_emitted: false,
            pending_empty_drain: false,
            num_output_buffers: 0,
            coded_size: DEFAULT_CODED_SIZE,
            stream_params: StreamParams {
                min_output_buffers: 4,
                coded_size: DEFAULT_CODED_SIZE,
                visible_rect: Rect {
                    left: 0,
                    top: 0,
                    width: DEFAULT_CODED_SIZE.0,
                    height: DEFAULT_CODED_SIZE.1,
                },
            },
            available_output_frames: Default::default(),
            events: EventQueue::new().map_err(|_| libc::EIO)?,
        })
    }

    fn close_session(&mut self, _session: Self::Session) {}

    fn enum_formats(
        &self,
        _session: &VideoDecoderSession<Self::Session>,
        direction: QueueDirection,
        index: u32,
    ) -> Option<bindings::v4l2_fmtdesc> {
        let pixelformat = match direction {
            QueueDirection::Output => self.codecs.iter().map(|f| *f.0).nth(index as usize)? as u32,
            QueueDirection::Capture => SUPPORTED_OUTPUT_FORMATS
                .iter()
                .copied()
                .nth(index as usize)? as u32,
        };

        Some(bindings::v4l2_fmtdesc {
            index,
            type_: QueueType::from_dir_and_class(direction, QueueClass::VideoMplane) as u32,
            pixelformat,
            ..Default::default()
        })
    }

    fn frame_sizes(&self, pixel_format: u32) -> Option<bindings::v4l2_frmsize_stepwise> {
        // Only return a value for valid formats.
        let _ = CaptureFormat::n(pixel_format)?;

        Some(bindings::v4l2_frmsize_stepwise {
            min_width: MIN_CODED_DIMENSION,
            max_width: MAX_CODED_DIMENSION,
            step_width: 1,
            min_height: MIN_CODED_DIMENSION,
            max_height: MAX_CODED_DIMENSION,
            step_height: 1,
        })
    }

    fn adjust_format(
        &self,
        session: &Self::Session,
        direction: QueueDirection,
        format: V4l2MplaneFormat,
    ) -> V4l2MplaneFormat {
        // Apply the requested pixel format or fall back to the current one.
        let pix_mp = match direction {
            QueueDirection::Output => {
                let pixelformat = OutputFormat::n(format.pixelformat().to_u32())
                    .unwrap_or(session.input_format.0);
                let requested_size = format.size();
                let coded_size = if session.can_update_coded_size_hint()
                    && requested_size.0 > 0
                    && requested_size.1 > 0
                {
                    clamp_coded_size(requested_size)
                } else {
                    session.stream_params.coded_size
                };
                let requested_sizeimage = format
                    .planes()
                    .first()
                    .map(|plane| plane.sizeimage)
                    .filter(|&size| size > 0)
                    .unwrap_or(session.input_sizeimage);

                pixelformat.into_v4l2_pix_format(coded_size, requested_sizeimage)
            }
            QueueDirection::Capture => {
                let pixelformat = CaptureFormat::n(format.pixelformat().to_u32())
                    .unwrap_or(session.output_format);

                pixelformat.into_v4l2_pix_format(session.coded_size)
            }
        };

        V4l2MplaneFormat::from((direction, pix_mp))
    }

    fn apply_format(
        &self,
        session: &mut Self::Session,
        direction: QueueDirection,
        format: &V4l2MplaneFormat,
    ) {
        match direction {
            QueueDirection::Output => {
                let output_format = match OutputFormat::n(format.pixelformat().to_u32()) {
                    Some(format) => format,
                    None => return,
                };
                let avcodec = match self.codecs.get(&output_format).copied() {
                    Some(codec) => codec,
                    None => return,
                };

                session.input_format = (output_format, avcodec);

                if session.can_update_coded_size_hint() {
                    let size = format.size();
                    if size.0 > 0 && size.1 > 0 {
                        let size = clamp_coded_size(size);
                        session.stream_params.coded_size = size;
                        session.coded_size = size;
                        session.stream_params.visible_rect = Rect::new(0, 0, size.0, size.1);
                    }
                }

                if let Some(plane) = format.planes().first() {
                    if plane.sizeimage > 0 {
                        session.input_sizeimage = plane.sizeimage;
                    }
                }
            }
            QueueDirection::Capture => {
                session.output_format = match CaptureFormat::n(format.pixelformat().to_u32()) {
                    Some(format) => format,
                    None => return,
                }
            }
        }
    }
}

/// Compute the visible `Rect` from an `AVFrame`'s coded dimensions and edge crop margins.
///
/// In FFmpeg's `AVFrame`, `crop_{left,top,right,bottom}` are the number of pixels to discard from
/// each edge rather than bounding-box coordinates. Negative coded dimensions and over-sized crop
/// margins are clamped so offsets stay within the frame and width/height saturate at 0.
fn compute_visible_rect(
    coded_width: i32,
    coded_height: i32,
    crop_left: usize,
    crop_top: usize,
    crop_right: usize,
    crop_bottom: usize,
) -> Rect {
    let coded_width = coded_width.max(0) as usize;
    let coded_height = coded_height.max(0) as usize;
    let left = crop_left.min(coded_width);
    let top = crop_top.min(coded_height);
    let width = coded_width.saturating_sub(left.saturating_add(crop_right)) as u32;
    let height = coded_height.saturating_sub(top.saturating_add(crop_bottom)) as u32;
    Rect::new(left as i32, top as i32, width, height)
}
