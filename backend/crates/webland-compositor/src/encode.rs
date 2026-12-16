//! H.264 encode on the GPU, via VA-API.
//!
//! The stream has to carry 1080p60 inside a sane video bitrate. Deflated pixels
//! cannot get there; a scrolling terminal costs ~47 Mbit/s that way, because
//! deflate has no idea that this frame resembles the last one. H.264 does.
//!
//! Everything here is FFI. ffmpeg's safe Rust wrapper covers no part of the
//! hardware API, so the whole module is `unsafe` and the point of it is to keep
//! that contained: the surface it exposes is [`Encoder::new`] and
//! [`Encoder::encode`], and neither hands a raw pointer back out.
//!
//! There are two ways in, picked when the encoder is built:
//!
//! - [`Input::Dmabuf`] imports the client's own GPU buffer as `DRM_PRIME`, maps
//!   it to a VA-API surface and encodes from that. Nothing is copied and no
//!   pixel touches the CPU, which is gate 1.
//! - [`Input::Cpu`] uploads BGRA bytes instead, for `wl_shm` clients that never
//!   had a GPU buffer to begin with.
//!
//! Both converge on `scale_vaapi=nv12 -> h264_vaapi`.
//!
//! Where VA-API cannot encode (NVIDIA's VA-API driver only decodes), CPU input
//! goes to `h264_nvenc` instead: BGRA straight into NVENC, which converts and
//! encodes on the GPU. There is no zero-copy dmabuf path there.
#![allow(unsafe_code)]

use std::ffi::{CString, c_int};
use std::sync::OnceLock;

use ffmpeg_next::ffi::{
    AV_BUFFERSRC_FLAG_KEEP_REF, AV_CODEC_FLAG_LOW_DELAY, AV_HWFRAME_MAP_DIRECT,
    AV_HWFRAME_MAP_READ, AVBufferRef, AVCodecContext, AVDRMFrameDescriptor, AVERROR,
    AVFilterContext, AVFilterGraph, AVFrame, AVHWDeviceType, AVPacket, AVPictureType,
    AVPixelFormat, AVRational, EAGAIN, av_buffer_create, av_buffer_ref, av_buffer_unref,
    av_buffersink_get_frame, av_buffersink_get_hw_frames_ctx, av_buffersrc_add_frame_flags,
    av_buffersrc_parameters_alloc, av_buffersrc_parameters_set, av_frame_alloc, av_frame_free,
    av_frame_get_buffer, av_frame_make_writable, av_frame_unref, av_free, av_hwdevice_ctx_create,
    av_hwdevice_ctx_create_derived, av_hwframe_ctx_alloc, av_hwframe_ctx_create_derived,
    av_hwframe_ctx_init, av_hwframe_map, av_opt_set, av_packet_alloc, av_packet_free,
    av_packet_unref, avcodec_alloc_context3, avcodec_find_encoder_by_name, avcodec_free_context,
    avcodec_open2, avcodec_receive_packet, avcodec_send_frame, avfilter_get_by_name,
    avfilter_graph_alloc, avfilter_graph_alloc_filter, avfilter_graph_config, avfilter_graph_free,
    avfilter_init_str, avfilter_link,
};

/// Frames between forced keyframes. The socket is reliable and a browser that
/// joins, resizes or loses its decoder asks for a keyframe itself, so a periodic
/// one buys nothing but bytes: at 120 it was every 2 s, 11.5% of a scrolling
/// terminal's bandwidth, and 2 MB at 4K. Only frames that are encoded count, so
/// an idle surface never reaches it.
const GOP_FRAMES: i32 = 3600;

/// Whether VA-API can encode on the render node, once [`vaapi_encodes`] has
/// asked. Spares every new surface a VA-API attempt that is known to fail.
static VAAPI: OnceLock<bool> = OnceLock::new();

/// What came back from a call to the encoder.
#[derive(Debug)]
pub enum Encoded {
    /// An access unit, ready for the wire.
    Packet(Vec<u8>),
    /// The frame was accepted but the encoder has not emitted a packet yet.
    ///
    /// Not a failure: an encoder holds a frame or two before it produces output.
    /// The distinction matters because the caller must not fall back to another
    /// codec here; the frame is already in this stream, and sending it again by
    /// another route would both duplicate it and leave a hole in the video.
    Pending,
    /// The frame could not be encoded at all; use something else.
    Failed,
}

/// Where the encoder's frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// The client's own GPU buffer, imported as `DRM_PRIME`. No copy.
    Dmabuf,
    /// BGRA bytes uploaded from system memory, for `wl_shm` clients.
    Cpu,
}

/// Why the encoder could not be built. Deliberately coarse: every one of these
/// means the same thing to the caller, which is to stay on the deflate path.
#[derive(Debug)]
pub struct Error(&'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Error {}

/// A VA-API H.264 encoder bound to one surface size.
///
/// A resize needs a new one: the filter graph and the encoder both bake the
/// dimensions in, and a stream whose size changes mid-flight is not something a
/// browser's `VideoDecoder` will thank us for.
pub struct Encoder {
    device: *mut AVBufferRef,
    graph: *mut AVFilterGraph,
    src: *mut AVFilterContext,
    sink: *mut AVFilterContext,
    codec: *mut AVCodecContext,
    frame: *mut AVFrame,
    hw_frame: *mut AVFrame,
    packet: *mut AVPacket,
    width: u32,
    height: u32,
    /// The surface's real width, which is the stride of the pixels handed to
    /// [`Encoder::encode`], not the same as the width actually encoded.
    source_width: u32,
    pts: i64,
    input: Input,
    /// Encoding with NVENC from system memory: no filter graph, the BGRA frame
    /// goes to the codec as it is.
    nvenc: bool,
    // Dmabuf input only: the DRM side of the import and the frames it maps through.
    drm_device: *mut AVBufferRef,
    drm_frames: *mut AVBufferRef,
    vaapi_frames: *mut AVBufferRef,
    drm_frame: *mut AVFrame,
    mapped: *mut AVFrame,
    // The descriptor the DRM frame points at. Owned here so it outlives the
    // frame that references it, and reused rather than reallocated per frame.
    descriptor: Box<AVDRMFrameDescriptor>,
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// How wide and tall one H.264 macroblock is.
const MACROBLOCK: u32 = 16;

/// A dimension rounded down to whole macroblocks.
///
/// The frontend rounds the sizes it asks clients for the same way, so the two
/// ends agree on what a surface's size can be.
#[must_use]
pub const fn whole_blocks(value: u32) -> u32 {
    value & !(MACROBLOCK - 1)
}

impl Encoder {
    /// Build an encoder for `width`x`height` BGRA input on the given render node.
    ///
    /// # Errors
    /// Returns an error if VA-API is unavailable, `h264_vaapi` is missing, or
    /// the filter graph will not configure, and for CPU input NVENC will not
    /// open either, all of which mean "use deflate".
    pub fn new(
        node: &str,
        width: u32,
        height: u32,
        bitrate: i64,
        input: Input,
        format: u32,
        modifier: u64,
    ) -> Result<Self, Error> {
        // Whole macroblocks, not merely even.
        //
        // H.264 codes in 16x16 blocks, so a picture that is not a multiple of
        // 16 is coded at the next multiple up and carries cropping to say where
        // it really ends. Decoders are supposed to honour that; Firefox's VA-API
        // path paints the whole surface instead, and the padding it adds is
        // never initialised: zeroed NV12, which is the bright green strip that
        // appeared down the right of every window whose width was not a
        // multiple of 16.
        //
        // So there is nothing to crop: encode the whole blocks that fit and
        // announce *that* as the surface. A client picks its own size, a
        // terminal rounds to whole character cells, so the cost is up to
        // fifteen pixels of such a window's own edge padding, which is a great
        // deal less than a green bar. Clients that take the size they are
        // configured at lose nothing at all, because the browser asks for
        // multiples of 16 (see the frontend's `aligned`).
        let (encoded_width, encoded_height) = (whole_blocks(width), whole_blocks(height));
        if encoded_width == 0 || encoded_height == 0 {
            // Smaller than one macroblock in either direction: a tooltip, a
            // one-line menu. The pixel codecs have no alignment to keep and
            // take these exactly as they are.
            return Err(Error("surface is smaller than a macroblock"));
        }
        let vaapi = if VAAPI.get() == Some(&false) {
            Err(Error("VA-API cannot encode here"))
        } else {
            let mut enc = Self::blank(encoded_width, encoded_height, width, input);
            // SAFETY: every pointer starts null and `Drop` frees whatever got
            // set, so an error at any step below still unwinds cleanly.
            unsafe { enc.build(node, bitrate, format, modifier) }.map(|()| enc)
        };
        match vaapi {
            Err(err) if input == Input::Cpu => {
                let mut enc = Self::blank(encoded_width, encoded_height, width, input);
                // SAFETY: as above, on a fresh encoder.
                unsafe { enc.build_nvenc(bitrate) }.map_err(|nvenc| {
                    tracing::debug!(vaapi = %err, %nvenc, "neither H.264 encoder opened");
                    err
                })?;
                Ok(enc)
            }
            other => other,
        }
    }

    /// An encoder with nothing allocated yet.
    fn blank(width: u32, height: u32, source_width: u32, input: Input) -> Self {
        Encoder {
            device: std::ptr::null_mut(),
            graph: std::ptr::null_mut(),
            src: std::ptr::null_mut(),
            sink: std::ptr::null_mut(),
            codec: std::ptr::null_mut(),
            frame: std::ptr::null_mut(),
            hw_frame: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            width,
            height,
            source_width,
            pts: 0,
            input,
            nvenc: false,
            drm_device: std::ptr::null_mut(),
            drm_frames: std::ptr::null_mut(),
            vaapi_frames: std::ptr::null_mut(),
            drm_frame: std::ptr::null_mut(),
            mapped: std::ptr::null_mut(),
            // SAFETY: an all-zero descriptor is a valid empty one; `encode_dmabuf`
            // fills it before anything reads it.
            descriptor: Box::new(unsafe { std::mem::zeroed() }),
        }
    }

    /// Open `h264_nvenc` on BGRA frames from system memory.
    ///
    /// # Safety
    /// Called once, on a fresh [`Encoder::blank`], before any encoding.
    unsafe fn build_nvenc(&mut self, bitrate: i64) -> Result<(), Error> {
        let name = CString::new("h264_nvenc").map_err(|_| Error("bad encoder name"))?;
        let codec = unsafe { avcodec_find_encoder_by_name(name.as_ptr()) };
        if codec.is_null() {
            return Err(Error("ffmpeg has no h264_nvenc encoder"));
        }
        self.codec = unsafe { avcodec_alloc_context3(codec) };
        if self.codec.is_null() {
            return Err(Error("encoder alloc failed"));
        }
        // SAFETY: `self.codec` was just allocated and is ours alone.
        unsafe {
            let c = &mut *self.codec;
            c.width = i32::try_from(self.width).map_err(|_| Error("surface too wide"))?;
            c.height = i32::try_from(self.height).map_err(|_| Error("surface too tall"))?;
            c.pix_fmt = AVPixelFormat::AV_PIX_FMT_BGRA;
            c.time_base = AVRational { num: 1, den: 1000 };
            c.framerate = AVRational { num: 60, den: 1 };
            c.bit_rate = bitrate;
            c.max_b_frames = 0;
            c.gop_size = GOP_FRAMES;
            c.flags |= AV_CODEC_FLAG_LOW_DELAY.cast_signed();
        }
        // The lowest-latency settings NVENC has, and an I picture asked for by
        // `pict_type` made an IDR, which is what a joining browser needs.
        for (key, value) in [
            ("preset", "p1"),
            ("tune", "ull"),
            ("zerolatency", "1"),
            ("delay", "0"),
            ("forced-idr", "1"),
        ] {
            let key = CString::new(key).map_err(|_| Error("bad option name"))?;
            let value = CString::new(value).map_err(|_| Error("bad option value"))?;
            // SAFETY: the context is allocated and not yet open.
            let set =
                unsafe { av_opt_set((*self.codec).priv_data, key.as_ptr(), value.as_ptr(), 0) };
            // Still worth encoding without it, so said rather than refused:
            // an older FFmpeg lacks the newer presets and tunings.
            if set < 0 {
                tracing::warn!(?key, ?value, code = set, "h264_nvenc refused an option");
            }
        }
        if unsafe { avcodec_open2(self.codec, codec, std::ptr::null_mut()) } < 0 {
            return Err(Error("h264_nvenc will not open"));
        }
        // Frames go in from memory: no hardware frame to pull them into.
        self.frame = unsafe { av_frame_alloc() };
        self.packet = unsafe { av_packet_alloc() };
        if self.frame.is_null() || self.packet.is_null() {
            return Err(Error("frame alloc failed"));
        }
        // SAFETY: freshly allocated, at the encoder's own dimensions.
        unsafe {
            let f = &mut *self.frame;
            f.format = AVPixelFormat::AV_PIX_FMT_BGRA as c_int;
            f.width = i32::try_from(self.width).map_err(|_| Error("surface too wide"))?;
            f.height = i32::try_from(self.height).map_err(|_| Error("surface too tall"))?;
            if av_frame_get_buffer(self.frame, 0) < 0 {
                return Err(Error("frame buffer alloc failed"));
            }
        }
        self.nvenc = true;
        Ok(())
    }

    /// # Safety
    /// Called once, on a freshly zeroed `Encoder`, before any encoding.
    unsafe fn build(
        &mut self,
        node: &str,
        bitrate: i64,
        format: u32,
        modifier: u64,
    ) -> Result<(), Error> {
        let node_c = CString::new(node).map_err(|_| Error("render node path has a NUL"))?;
        let node = node_c;
        if unsafe {
            av_hwdevice_ctx_create(
                &raw mut self.device,
                AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                node.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            return Err(Error("no VA-API device"));
        }

        self.graph = unsafe { avfilter_graph_alloc() };
        if self.graph.is_null() {
            return Err(Error("filter graph alloc failed"));
        }

        // buffer -> hwupload -> scale_vaapi -> buffersink, linked by hand. The
        // parser would do this too, but it wants the hw device attached to a
        // filter we can only reach after parsing, so linking directly is less
        // code than parsing and then going looking.
        // Dmabuf input needs the DRM side built first: the graph's source is fed
        // already-VA-API frames, so it has to be told which frame pool they come
        // from before it will configure.
        if self.input == Input::Dmabuf {
            unsafe { self.build_import(&node, format, modifier) }?;
        }

        let pix_fmt = match self.input {
            Input::Dmabuf => AVPixelFormat::AV_PIX_FMT_VAAPI,
            Input::Cpu => AVPixelFormat::AV_PIX_FMT_BGRA,
        };
        let args = format!(
            "video_size={}x{}:pix_fmt={}:time_base=1/1000:pixel_aspect=1/1",
            self.width, self.height, pix_fmt as c_int,
        );
        // The source is allocated and configured before it is initialised: with a
        // hardware pix_fmt it validates its frame pool during init, so a pool
        // attached afterwards is one it has already refused to start without.
        let src = unsafe { self.alloc_filter("buffer", "in") }?;
        if self.input == Input::Dmabuf {
            let params = unsafe { av_buffersrc_parameters_alloc() };
            if params.is_null() {
                return Err(Error("buffersrc parameter alloc failed"));
            }
            // SAFETY: freshly allocated, and freed on both paths out.
            let set = unsafe {
                (*params).hw_frames_ctx = self.vaapi_frames;
                let set = av_buffersrc_parameters_set(src, params);
                av_free(params.cast());
                set
            };
            if set < 0 {
                return Err(Error("buffersrc will not take the frame pool"));
            }
        }
        unsafe { init_filter(src, Some(&args)) }?;

        let scale = unsafe { self.filter("scale_vaapi", "scale", Some("format=nv12"), false) }?;
        let sink = unsafe { self.filter("buffersink", "out", None, false) }?;
        let links: Vec<(*mut AVFilterContext, *mut AVFilterContext)> = match self.input {
            Input::Dmabuf => vec![(src, scale), (scale, sink)],
            Input::Cpu => {
                let upload = unsafe { self.filter("hwupload", "upload", None, true) }?;
                vec![(src, upload), (upload, scale), (scale, sink)]
            }
        };
        for (from, to) in links {
            if unsafe { avfilter_link(from, 0, to, 0) } < 0 {
                return Err(Error("filter link failed"));
            }
        }
        if unsafe { avfilter_graph_config(self.graph, std::ptr::null_mut()) } < 0 {
            return Err(Error("filter graph will not configure"));
        }
        self.src = src;
        self.sink = sink;

        // The encoder has to share the frame pool the graph ends up allocating
        // from, or it has nowhere to read the surfaces it is handed.
        let frames = unsafe { av_buffersink_get_hw_frames_ctx(self.sink) };
        if frames.is_null() {
            return Err(Error("filter graph produced no hardware frames"));
        }

        let name = CString::new("h264_vaapi").map_err(|_| Error("bad encoder name"))?;
        let codec = unsafe { avcodec_find_encoder_by_name(name.as_ptr()) };
        if codec.is_null() {
            return Err(Error("ffmpeg has no h264_vaapi encoder"));
        }
        self.codec = unsafe { avcodec_alloc_context3(codec) };
        if self.codec.is_null() {
            return Err(Error("encoder alloc failed"));
        }
        // SAFETY: `self.codec` was just allocated and is ours alone.
        unsafe {
            let c = &mut *self.codec;
            c.width = i32::try_from(self.width).map_err(|_| Error("surface too wide"))?;
            c.height = i32::try_from(self.height).map_err(|_| Error("surface too tall"))?;
            c.pix_fmt = AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.time_base = AVRational { num: 1, den: 1000 };
            c.framerate = AVRational { num: 60, den: 1 };
            c.bit_rate = bitrate;
            // No B-frames and no reordering: this is a desktop, and a frame the
            // browser cannot show until the next one arrives is a frame of
            // added latency on every interaction.
            c.max_b_frames = 0;
            c.gop_size = GOP_FRAMES;
            c.flags |= AV_CODEC_FLAG_LOW_DELAY.cast_signed();
            c.hw_frames_ctx = av_buffer_ref(frames);
            if c.hw_frames_ctx.is_null() {
                return Err(Error("could not reference the frame pool"));
            }
        }
        // Emit each frame as soon as it is encoded. The VA-API encoder defaults
        // to holding frames back to keep the GPU busy, which is the right trade
        // for a file and the wrong one for a desktop: an idle surface produces
        // its next frame seconds later, so a held frame is a screen that never
        // updates rather than a pipeline that stays full.
        let depth = CString::new("async_depth").map_err(|_| Error("bad option name"))?;
        let one = CString::new("1").map_err(|_| Error("bad option value"))?;
        // SAFETY: the context is allocated and not yet open.
        unsafe {
            av_opt_set((*self.codec).priv_data, depth.as_ptr(), one.as_ptr(), 0);
        }
        if unsafe { avcodec_open2(self.codec, codec, std::ptr::null_mut()) } < 0 {
            return Err(Error("h264_vaapi will not open"));
        }

        self.frame = unsafe { av_frame_alloc() };
        self.hw_frame = unsafe { av_frame_alloc() };
        self.packet = unsafe { av_packet_alloc() };
        if self.frame.is_null() || self.hw_frame.is_null() || self.packet.is_null() {
            return Err(Error("frame alloc failed"));
        }
        // SAFETY: freshly allocated, and the dimensions are the ones the graph
        // was configured with.
        unsafe {
            let f = &mut *self.frame;
            f.format = AVPixelFormat::AV_PIX_FMT_BGRA as c_int;
            f.width = i32::try_from(self.width).map_err(|_| Error("surface too wide"))?;
            f.height = i32::try_from(self.height).map_err(|_| Error("surface too tall"))?;
            if av_frame_get_buffer(self.frame, 0) < 0 {
                return Err(Error("frame buffer alloc failed"));
            }
        }
        Ok(())
    }

    /// Build the DRM device and the two frame pools the import maps between.
    ///
    /// # Safety
    /// Called once from `build`, before any encoding.
    unsafe fn build_import(
        &mut self,
        node: &CString,
        format: u32,
        modifier: u64,
    ) -> Result<(), Error> {
        if unsafe {
            av_hwdevice_ctx_create(
                &raw mut self.drm_device,
                AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
                node.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            return Err(Error("no DRM device"));
        }
        // Derive VA-API from that same DRM device rather than opening it twice:
        // a mapping between unrelated devices is a copy, which is the thing we
        // are here to avoid.
        let mut derived: *mut AVBufferRef = std::ptr::null_mut();
        if unsafe {
            av_hwdevice_ctx_create_derived(
                &raw mut derived,
                AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                self.drm_device,
                0,
            )
        } < 0
        {
            return Err(Error("VA-API will not derive from the DRM device"));
        }
        // SAFETY: `self.device` holds a VA-API device from `build`; swap in the
        // derived one and release the original.
        unsafe {
            av_buffer_unref(&raw mut self.device);
            self.device = derived;
        }

        self.drm_frames = unsafe { av_hwframe_ctx_alloc(self.drm_device) };
        if self.drm_frames.is_null() {
            return Err(Error("DRM frame pool alloc failed"));
        }
        // SAFETY: freshly allocated; `data` is an AVHWFramesContext by contract.
        unsafe {
            #[allow(clippy::cast_ptr_alignment)] // ffmpeg allocates this aligned.
            let frames = (*self.drm_frames)
                .data
                .cast::<ffmpeg_next::ffi::AVHWFramesContext>();
            (*frames).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
            (*frames).sw_format = drm_to_pixel_format(format)?;
            (*frames).width = i32::try_from(self.width).map_err(|_| Error("surface too wide"))?;
            (*frames).height = i32::try_from(self.height).map_err(|_| Error("surface too tall"))?;
            // Frames are supplied by the client, not allocated from this pool.
            (*frames).initial_pool_size = 0;
            if av_hwframe_ctx_init(self.drm_frames) < 0 {
                return Err(Error("DRM frame pool will not initialise"));
            }
        }

        if unsafe {
            av_hwframe_ctx_create_derived(
                &raw mut self.vaapi_frames,
                AVPixelFormat::AV_PIX_FMT_VAAPI,
                self.device,
                self.drm_frames,
                AV_HWFRAME_MAP_DIRECT as c_int,
            )
        } < 0
        {
            return Err(Error("VA-API frames will not derive from DRM frames"));
        }

        self.drm_frame = unsafe { av_frame_alloc() };
        self.mapped = unsafe { av_frame_alloc() };
        if self.drm_frame.is_null() || self.mapped.is_null() {
            return Err(Error("import frame alloc failed"));
        }
        let _ = modifier;
        Ok(())
    }

    /// Encode straight from a client's GPU buffer.
    ///
    /// `planes` is one `(fd, offset, stride)` per plane, `modifier` the buffer's
    /// DRM format modifier. Nothing here reads the pixels: the fds are handed to
    /// VA-API, which encodes from the memory the client already rendered into.
    ///
    /// Returns `None` on any import or encode failure; the caller falls back to
    /// the copying path rather than dropping the surface.
    #[must_use]
    pub fn encode_dmabuf(
        &mut self,
        planes: &[(i32, u32, u32)],
        format: u32,
        modifier: u64,
        keyframe: bool,
    ) -> Encoded {
        if self.input != Input::Dmabuf || planes.is_empty() || planes.len() > 4 {
            return Encoded::Failed;
        }
        // Rebuild the descriptor in place. Objects are distinct fds, not planes:
        // a compressed AMD buffer arrives as two planes, pixels and the DCC
        // metadata, that share one buffer object at different offsets, and
        // VA-API refuses to map a frame made of more than one object.
        let descriptor = &mut *self.descriptor;
        *descriptor = unsafe { std::mem::zeroed() };
        descriptor.nb_layers = 1;
        descriptor.layers[0].format = format;
        descriptor.layers[0].nb_planes = i32::try_from(planes.len()).ok().unwrap_or_default();
        let mut objects = [0i32; 4];
        let mut num_objects = 0usize;
        for (i, &(fd, offset, stride)) in planes.iter().enumerate() {
            let object = if let Some(existing) =
                objects[..num_objects].iter().position(|&seen| seen == fd)
            {
                existing
            } else {
                let index = num_objects;
                objects[index] = fd;
                num_objects += 1;
                descriptor.objects[index].fd = fd;
                descriptor.objects[index].size = 0;
                descriptor.objects[index].format_modifier = modifier;
                index
            };
            descriptor.layers[0].planes[i].object_index =
                i32::try_from(object).ok().unwrap_or_default();
            descriptor.layers[0].planes[i].offset =
                isize::try_from(offset).ok().unwrap_or_default();
            descriptor.layers[0].planes[i].pitch = isize::try_from(stride).ok().unwrap_or_default();
        }
        descriptor.nb_objects = i32::try_from(num_objects).ok().unwrap_or_default();

        // SAFETY: the frames and pools live as long as `self`, and the
        // descriptor is owned by `self` so it outlives the frame pointing at it.
        unsafe {
            av_frame_unref(self.drm_frame);
            let f = &mut *self.drm_frame;
            f.format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
            f.width = i32::try_from(self.width).ok().unwrap_or_default();
            f.height = i32::try_from(self.height).ok().unwrap_or_default();
            f.hw_frames_ctx = av_buffer_ref(self.drm_frames);
            if f.hw_frames_ctx.is_null() {
                return Encoded::Failed;
            }
            let bytes = std::ptr::from_mut(descriptor).cast::<u8>();
            f.data[0] = bytes;
            // ffmpeg wants a buf[0] to consider the frame reference-counted. The
            // descriptor is ours, so the free callback deliberately does nothing.
            f.buf[0] = av_buffer_create(
                bytes,
                std::mem::size_of::<AVDRMFrameDescriptor>(),
                Some(no_free),
                std::ptr::null_mut(),
                0,
            );
            if f.buf[0].is_null() {
                return Encoded::Failed;
            }

            av_frame_unref(self.mapped);
            (*self.mapped).format = AVPixelFormat::AV_PIX_FMT_VAAPI as c_int;
            (*self.mapped).hw_frames_ctx = av_buffer_ref(self.vaapi_frames);
            if (*self.mapped).hw_frames_ctx.is_null() {
                return Encoded::Failed;
            }
            let mapped = av_hwframe_map(
                self.mapped,
                self.drm_frame,
                (AV_HWFRAME_MAP_DIRECT as c_int) | (AV_HWFRAME_MAP_READ as c_int),
            );
            if mapped < 0 {
                tracing::debug!(mapped, "dmabuf map failed");
                return Encoded::Failed;
            }
            (*self.mapped).pts = self.pts;
            self.pts += 1;
        }

        self.drain(self.mapped, keyframe)
    }

    /// Create one filter, optionally attaching the VA-API device to it.
    unsafe fn filter(
        &mut self,
        kind: &str,
        name: &str,
        args: Option<&str>,
        needs_device: bool,
    ) -> Result<*mut AVFilterContext, Error> {
        // Allocate and initialise as two steps: `hwupload` reads its device
        // reference during init, so a filter created and initialised in one call
        // has already failed by the time we could attach one.
        let ctx = unsafe { self.alloc_filter(kind, name) }?;
        if needs_device {
            // SAFETY: `ctx` was just allocated in our graph and is uninitialised.
            unsafe {
                (*ctx).hw_device_ctx = av_buffer_ref(self.device);
                if (*ctx).hw_device_ctx.is_null() {
                    return Err(Error("could not reference the VA-API device"));
                }
            }
        }
        unsafe { init_filter(ctx, args) }?;
        Ok(ctx)
    }

    /// Allocate a filter without initialising it, so whatever it validates at
    /// init time can be attached first.
    unsafe fn alloc_filter(
        &mut self,
        kind: &str,
        name: &str,
    ) -> Result<*mut AVFilterContext, Error> {
        let kind_c = CString::new(kind).map_err(|_| Error("bad filter name"))?;
        let name_c = CString::new(name).map_err(|_| Error("bad filter name"))?;
        let filter = unsafe { avfilter_get_by_name(kind_c.as_ptr()) };
        if filter.is_null() {
            return Err(Error("ffmpeg is missing a filter we need"));
        }
        let ctx = unsafe { avfilter_graph_alloc_filter(self.graph, filter, name_c.as_ptr()) };
        if ctx.is_null() {
            return Err(Error("filter alloc failed"));
        }
        Ok(ctx)
    }

    /// Which kind of frame this encoder accepts.
    #[must_use]
    pub fn input(&self) -> Input {
        self.input
    }

    /// The surface size this encoder was built for.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Encode one tightly-packed BGRA frame, returning an Annex B access unit.
    ///
    /// `keyframe` forces an IDR, which is what a browser joining mid-stream
    /// needs before it can decode anything at all.
    ///
    /// Returns `None` when the encoder accepted the frame but has no packet yet,
    /// and on any encode error; a dropped frame is recoverable, and the next
    /// keyframe resynchronises the browser.
    #[must_use]
    pub fn encode(&mut self, bgra: &[u8], keyframe: bool) -> Encoded {
        let stride = self.source_width as usize * 4;
        let row = self.width as usize * 4;
        if bgra.len() < stride * self.height as usize {
            return Encoded::Failed;
        }
        // SAFETY: the frame was allocated with these dimensions and BGRA format,
        // and we copy row by row using ffmpeg's own stride, never our own.
        unsafe {
            // The graph still holds a reference to the last frame we sent, so
            // this may hand us fresh storage rather than let us scribble on a
            // buffer something downstream is reading.
            if av_frame_make_writable(self.frame) < 0 {
                return Encoded::Failed;
            }
            let f = &mut *self.frame;
            let Ok(dst_stride) = usize::try_from(f.linesize[0]) else {
                return Encoded::Failed;
            };
            for line in 0..self.height as usize {
                let Some(src) = bgra.get(line * stride..line * stride + row) else {
                    return Encoded::Failed;
                };
                let dst = f.data[0].add(line * dst_stride);
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, row);
            }
            f.pts = self.pts;
            self.pts += 1;
        }

        self.drain(self.frame, keyframe)
    }

    /// Push one frame through the graph (straight to the codec, for NVENC) and
    /// pull the encoded packet back out.
    fn drain(&mut self, frame: *mut AVFrame, keyframe: bool) -> Encoded {
        if self.nvenc {
            // SAFETY: the frame and codec are live for the lifetime of `self`.
            unsafe {
                (*frame).pict_type = if keyframe {
                    AVPictureType::AV_PICTURE_TYPE_I
                } else {
                    AVPictureType::AV_PICTURE_TYPE_NONE
                };
                if avcodec_send_frame(self.codec, frame) < 0 {
                    return Encoded::Failed;
                }
            }
            return self.receive();
        }
        // SAFETY: all four pointers are live for the lifetime of `self`.
        unsafe {
            // KEEP_REF, or the call takes our buffer and leaves the frame
            // empty; the next frame would then copy into a null plane.
            let pushed =
                av_buffersrc_add_frame_flags(self.src, frame, AV_BUFFERSRC_FLAG_KEEP_REF as c_int);
            if pushed < 0 {
                tracing::debug!(pushed, "filter graph rejected the frame");
                return Encoded::Failed;
            }
            av_frame_unref(self.hw_frame);
            let pulled = av_buffersink_get_frame(self.sink, self.hw_frame);
            if pulled < 0 {
                tracing::debug!(pulled, "filter graph produced nothing");
                return Encoded::Failed;
            }
            (*self.hw_frame).pict_type = if keyframe {
                AVPictureType::AV_PICTURE_TYPE_I
            } else {
                AVPictureType::AV_PICTURE_TYPE_NONE
            };
            if avcodec_send_frame(self.codec, self.hw_frame) < 0 {
                return Encoded::Failed;
            }
        }
        self.receive()
    }

    /// The packet for the frame just sent, if the codec has one yet.
    fn receive(&mut self) -> Encoded {
        // SAFETY: the codec and packet are live for the lifetime of `self`.
        unsafe {
            av_packet_unref(self.packet);
            let got = avcodec_receive_packet(self.codec, self.packet);
            if got < 0 {
                // EAGAIN is the encoder saying "accepted, but I need another
                // frame first". Reporting that as failure made the caller send
                // the same picture as deflate instead, so the codec flapped and
                // the video stream lost frames it had already swallowed.
                return if got == AVERROR(EAGAIN) {
                    Encoded::Pending
                } else {
                    tracing::debug!(got, "encoder failed");
                    Encoded::Failed
                };
            }
            let p = &*self.packet;
            let Ok(len) = usize::try_from(p.size) else {
                return Encoded::Failed;
            };
            let bytes = std::slice::from_raw_parts(p.data, len).to_vec();
            av_packet_unref(self.packet);
            Encoded::Packet(bytes)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: each of these frees a pointer this type allocated, and ffmpeg's
        // free functions all accept null.
        unsafe {
            av_packet_free(&raw mut self.packet);
            av_frame_free(&raw mut self.hw_frame);
            av_frame_free(&raw mut self.frame);
            avcodec_free_context(&raw mut self.codec);
            av_frame_free(&raw mut self.mapped);
            av_frame_free(&raw mut self.drm_frame);
            avfilter_graph_free(&raw mut self.graph);
            av_buffer_unref(&raw mut self.vaapi_frames);
            av_buffer_unref(&raw mut self.drm_frames);
            av_buffer_unref(&raw mut self.device);
            av_buffer_unref(&raw mut self.drm_device);
        }
    }
}

/// `av_buffer_create` insists on a free callback; the descriptor it wraps is
/// owned by the [`Encoder`], so there is nothing here to free.
unsafe extern "C" fn no_free(_opaque: *mut std::ffi::c_void, _data: *mut u8) {}

/// Whether VA-API on this render node can encode H.264 at all, which is what
/// decides whether clients should be steered towards buffers it can import.
///
/// Built once, at a size that costs nothing: a driver that only decodes (the
/// NVIDIA one) opens the device fine and refuses only at the encoder.
#[must_use]
pub fn vaapi_encodes(node: &str) -> bool {
    let mut probe = Encoder::blank(64, 64, 64, Input::Cpu);
    // SAFETY: a fresh encoder, dropped right after.
    let works = unsafe { probe.build(node, 1_000_000, 0, 0) }.is_ok();
    let _ = VAAPI.set(works);
    works
}

/// Whether a client's dmabuf can be handed to the encoder as it is, which only
/// VA-API does. True until [`vaapi_encodes`] has said otherwise.
#[must_use]
pub fn imports_dmabufs() -> bool {
    VAAPI.get() != Some(&false)
}

/// Whether a client buffer in this DRM fourcc can go straight to the encoder.
///
/// The dmabuf global offers only these: a client offered more picks the richest
/// (a Vulkan swapchain takes 16-bit float if it can), and a buffer the encoder
/// cannot import is read back and deflated, at many times the CPU and bandwidth.
#[must_use]
pub fn imports(fourcc: u32) -> bool {
    drm_to_pixel_format(fourcc).is_ok()
}

/// The software format behind a DRM fourcc, which is what the DRM frame pool
/// wants to know.
///
/// Only the formats a client is plausibly going to hand us are listed; anything
/// else falls back to the copying path rather than guessing wrong.
fn drm_to_pixel_format(fourcc: u32) -> Result<AVPixelFormat, Error> {
    // Fourccs are little-endian packed ASCII, so these read backwards.
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AB24: u32 = u32::from_le_bytes(*b"AB24");
    const XB24: u32 = u32::from_le_bytes(*b"XB24");
    match fourcc {
        AR24 => Ok(AVPixelFormat::AV_PIX_FMT_BGRA),
        XR24 => Ok(AVPixelFormat::AV_PIX_FMT_BGR0),
        AB24 => Ok(AVPixelFormat::AV_PIX_FMT_RGBA),
        XB24 => Ok(AVPixelFormat::AV_PIX_FMT_RGB0),
        _ => Err(Error("client buffer format is not one we import")),
    }
}

/// Initialise a filter that has already been allocated and configured.
unsafe fn init_filter(ctx: *mut AVFilterContext, args: Option<&str>) -> Result<(), Error> {
    let args_c = args
        .map(|a| CString::new(a).map_err(|_| Error("bad filter args")))
        .transpose()?;
    if unsafe {
        avfilter_init_str(
            ctx,
            args_c.as_ref().map_or(std::ptr::null(), |a| a.as_ptr()),
        )
    } < 0
    {
        return Err(Error("filter creation failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::whole_blocks;

    /// The picture must never be larger than what whole macroblocks cover: an
    /// encoder that rounded *up* would be coding pixels the client's buffer
    /// does not have, and one that rounded to anything but 16 would leave the
    /// stream carrying cropping again, which is the green edge this exists to
    /// prevent.
    #[test]
    fn a_picture_is_always_whole_macroblocks_that_fit() {
        assert_eq!(whole_blocks(1178), 1168);
        assert_eq!(whole_blocks(555), 544);
        assert_eq!(whole_blocks(1920), 1920);
        // Smaller than one block: nothing to encode, and `Encoder::new` says so
        // rather than building a zero-sized graph.
        assert_eq!(whole_blocks(15), 0);
        for value in 0..4096u32 {
            let blocks = whole_blocks(value);
            assert!(blocks <= value, "{blocks} > {value}");
            assert_eq!(blocks % 16, 0, "{blocks} is not whole blocks");
            assert!(value - blocks < 16, "{value} lost more than a block");
        }
    }
}
