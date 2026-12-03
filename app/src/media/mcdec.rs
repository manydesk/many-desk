// Android: H.264 in hardware through MediaCodec (the NDK's AMediaCodec), as VideoToolbox
// does it on Apple devices. Before this the phone decoded in software (OpenH264) and fell
// behind on big moving pictures; the host then skipped frames for it.
//
// Byte-buffer output in I420 (colour format 19), NV12 (21), or "flexible" YUV — which in
// a byte buffer is I420 from Android's own software codecs and NV12 from the hardware ones.
// Anything else (an old vendor's tiled layout) fails every frame, and decode.rs goes back
// to OpenH264.
//
// A codec is made for each new SPS/PPS (the picture size changes with a zoomed phone's
// region), with them as csd-0/csd-1. Its output may come a frame or two after its input,
// so each frame's region (roi.rs) travels with its presentation time.
use crate::video::{Color, Picture, Planes};

#[cfg(target_os = "android")]
pub use codec::McDecoder;

const COLOR_I420: i32 = 19;
const COLOR_NV12: i32 = 21;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const COLOR_FLEXIBLE: i32 = 0x7F42_0888;

/// What the output buffers hold.
#[derive(Clone, Copy, Default)]
pub(crate) struct Layout {
    pub(crate) color: i32,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) stride: usize,
    pub(crate) slice: usize,
    pub(crate) crop: (usize, usize),
}

/// The codec itself (Android only; the buffer layout below is tested everywhere).
#[cfg(target_os = "android")]
mod codec {
    use std::collections::VecDeque;
    use std::ffi::{c_char, c_void, CString};
    use std::time::{Duration, Instant};

    use super::{copy_out, Layout, COLOR_FLEXIBLE, COLOR_I420, COLOR_NV12};
    use crate::video::{Color, Picture};

    #[repr(C)]
    struct AMediaCodecBufferInfo {
        offset: i32,
        size: i32,
        presentation_time_us: i64,
        flags: u32,
    }

    type Status = i32;

    #[link(name = "mediandk")]
    extern "C" {
        fn AMediaCodec_createDecoderByType(mime: *const c_char) -> *mut c_void;
        fn AMediaCodec_configure(codec: *mut c_void, format: *const c_void, surface: *mut c_void, crypto: *mut c_void, flags: u32) -> Status;
        fn AMediaCodec_start(codec: *mut c_void) -> Status;
        fn AMediaCodec_stop(codec: *mut c_void) -> Status;
        fn AMediaCodec_delete(codec: *mut c_void) -> Status;
        fn AMediaCodec_dequeueInputBuffer(codec: *mut c_void, timeout_us: i64) -> isize;
        fn AMediaCodec_getInputBuffer(codec: *mut c_void, idx: usize, size: *mut usize) -> *mut u8;
        fn AMediaCodec_queueInputBuffer(codec: *mut c_void, idx: usize, offset: i64, size: usize, time: u64, flags: u32) -> Status;
        fn AMediaCodec_dequeueOutputBuffer(codec: *mut c_void, info: *mut AMediaCodecBufferInfo, timeout_us: i64) -> isize;
        fn AMediaCodec_getOutputBuffer(codec: *mut c_void, idx: usize, size: *mut usize) -> *mut u8;
        fn AMediaCodec_getOutputFormat(codec: *mut c_void) -> *mut c_void;
        fn AMediaCodec_releaseOutputBuffer(codec: *mut c_void, idx: usize, render: bool) -> Status;
        fn AMediaFormat_new() -> *mut c_void;
        fn AMediaFormat_delete(format: *mut c_void) -> Status;
        fn AMediaFormat_setString(format: *mut c_void, name: *const c_char, value: *const c_char);
        fn AMediaFormat_setInt32(format: *mut c_void, name: *const c_char, value: i32);
        fn AMediaFormat_setBuffer(format: *mut c_void, name: *const c_char, data: *const c_void, size: usize);
        fn AMediaFormat_getInt32(format: *mut c_void, name: *const c_char, out: *mut i32) -> bool;
    }

    const INFO_TRY_AGAIN_LATER: isize = -1;
    const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
    const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
    /// How long a frame may wait for an input slot, and for its picture.
    const WAIT_IN: Duration = Duration::from_millis(30);
    const WAIT_OUT: Duration = Duration::from_millis(12);

    fn c(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    pub struct McDecoder {
        codec: *mut c_void,
        sps: Vec<u8>,
        pps: Vec<u8>,
        layout: Option<Layout>,
        /// each frame in the codec: its time and region
        pending: VecDeque<(u64, [f64; 4])>,
        next_pts: u64,
        /// Android's own software codecs lay "flexible" YUV out as I420, hardware ones as NV12
        software: bool,
        /// the chroma layout as the pictures themselves show it (some codecs say NV12 and
        /// write I420: the emulator's did, and every colour came out grey)
        seen: Option<i32>,
        /// its pictures come in a layout we can't read: every frame fails from now on, so
        /// decode.rs (which counts failures in a row) goes to OpenH264
        unusable: Option<String>,
    }

    unsafe impl Send for McDecoder {}

    impl McDecoder {
        pub fn new() -> Result<Self, String> {
            // a decoder for the type must exist (made for real at the first SPS)
            let probe = unsafe { AMediaCodec_createDecoderByType(c("video/avc").as_ptr()) };
            if probe.is_null() {
                return Err("no H.264 decoder".into());
            }
            unsafe { AMediaCodec_delete(probe) };
            Ok(McDecoder { codec: std::ptr::null_mut(), sps: Vec::new(), pps: Vec::new(), layout: None, pending: VecDeque::new(), next_pts: 0, software: false, seen: None, unusable: None })
        }

        pub fn name(&self) -> &'static str {
            "MediaCodec"
        }

        /// Starts clean at the next keyframe (a new codec then).
        pub fn reset(&mut self) {
            self.close();
            self.sps.clear();
            self.pps.clear();
        }

        fn close(&mut self) {
            if !self.codec.is_null() {
                unsafe {
                    AMediaCodec_stop(self.codec);
                    AMediaCodec_delete(self.codec);
                }
                self.codec = std::ptr::null_mut();
            }
            self.layout = None;
            self.seen = None;
            self.pending.clear();
        }

        fn open(&mut self) -> Result<(), String> {
            self.close();
            let with_start = |n: &[u8]| [&[0u8, 0, 0, 1][..], n].concat();
            let (sps, pps) = (with_start(&self.sps), with_start(&self.pps));
            unsafe {
                let codec = AMediaCodec_createDecoderByType(c("video/avc").as_ptr());
                if codec.is_null() {
                    return Err("no H.264 decoder".into());
                }
                let f = AMediaFormat_new();
                AMediaFormat_setString(f, c("mime").as_ptr(), c("video/avc").as_ptr());
                // the real size comes from the SPS; this only sizes buffers until then
                AMediaFormat_setInt32(f, c("width").as_ptr(), 1920);
                AMediaFormat_setInt32(f, c("height").as_ptr(), 1080);
                AMediaFormat_setInt32(f, c("max-input-size").as_ptr(), 8 << 20);
                AMediaFormat_setInt32(f, c("color-format").as_ptr(), COLOR_FLEXIBLE);
                // a picture out for each one in (Android 11+; ignored before), at full speed
                AMediaFormat_setInt32(f, c("low-latency").as_ptr(), 1);
                AMediaFormat_setInt32(f, c("priority").as_ptr(), 0);
                AMediaFormat_setBuffer(f, c("csd-0").as_ptr(), sps.as_ptr() as *const c_void, sps.len());
                AMediaFormat_setBuffer(f, c("csd-1").as_ptr(), pps.as_ptr() as *const c_void, pps.len());
                let st = AMediaCodec_configure(codec, f, std::ptr::null_mut(), std::ptr::null_mut(), 0);
                AMediaFormat_delete(f);
                if st != 0 || AMediaCodec_start(codec) != 0 {
                    AMediaCodec_delete(codec);
                    return Err(format!("configure {st}"));
                }
                self.codec = codec;
                let name = codec_name(codec);
                // (the emulator's goldfish codec says NV12 and writes I420, like these)
                self.software = name.starts_with("c2.android.") || name.starts_with("OMX.google.") || name.contains("goldfish");
                eprintln!("[decode] MediaCodec {name}");
            }
            Ok(())
        }

        /// Ok(Some(..)): a picture (perhaps of an earlier frame: the codec may hold one or two).
        pub fn decode(&mut self, au: &[u8], buf: Vec<u8>, color: Color) -> Result<Option<Picture>, String> {
            if let Some(e) = &self.unusable {
                return Err(e.clone());
            }
            let mut new_params = false;
            for n in crate::media::decode::nals(au) {
                match n[0] & 0x1f {
                    7 if n != self.sps.as_slice() => {
                        self.sps = n.to_vec();
                        new_params = true;
                    }
                    8 if n != self.pps.as_slice() => {
                        self.pps = n.to_vec();
                        new_params = true;
                    }
                    _ => {}
                }
            }
            if (new_params || self.codec.is_null()) && !self.sps.is_empty() && !self.pps.is_empty() {
                self.open()?;
            }
            if self.codec.is_null() {
                return Err("no parameter sets yet".into());
            }
            let region = crate::media::roi::read(au).unwrap_or(crate::media::roi::FULL);
            unsafe {
                // in: the access unit as it came (SPS/PPS in front of keyframes are fine)
                let idx = AMediaCodec_dequeueInputBuffer(self.codec, WAIT_IN.as_micros() as i64);
                if idx < 0 {
                    return Err("no input slot".into());
                }
                let mut cap = 0usize;
                let dst = AMediaCodec_getInputBuffer(self.codec, idx as usize, &mut cap);
                if dst.is_null() || cap < au.len() {
                    return Err(format!("input buffer {cap} < {}", au.len()));
                }
                std::ptr::copy_nonoverlapping(au.as_ptr(), dst, au.len());
                let pts = self.next_pts;
                self.next_pts += 16_667;
                if AMediaCodec_queueInputBuffer(self.codec, idx as usize, 0, au.len(), pts, 0) != 0 {
                    return Err("queue".into());
                }
                self.pending.push_back((pts, region));
                while self.pending.len() > 32 {
                    self.pending.pop_front();
                }
                // out: the newest picture ready now, waiting a little for this frame's own
                self.drain(buf, color)
            }
        }

        unsafe fn drain(&mut self, mut buf: Vec<u8>, color: Color) -> Result<Option<Picture>, String> {
            let until = Instant::now() + WAIT_OUT;
            let mut got: Option<Picture> = None;
            loop {
                let mut info = AMediaCodecBufferInfo { offset: 0, size: 0, presentation_time_us: 0, flags: 0 };
                // wait only while nothing came out yet
                let wait = if got.is_some() { 0 } else { until.saturating_duration_since(Instant::now()).as_micros() as i64 };
                let idx = AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, wait);
                match idx {
                    INFO_TRY_AGAIN_LATER => return Ok(got),
                    INFO_OUTPUT_FORMAT_CHANGED => {
                        self.layout = Some(self.read_layout()?);
                        continue;
                    }
                    INFO_OUTPUT_BUFFERS_CHANGED => continue,
                    i if i < 0 => return Err(format!("output {i}")),
                    _ => {}
                }
                let i = idx as usize;
                if info.flags & BUFFER_FLAG_CODEC_CONFIG != 0 || info.size <= 0 {
                    AMediaCodec_releaseOutputBuffer(self.codec, i, false);
                    continue;
                }
                let layout = match self.layout {
                    Some(l) => l,
                    None => {
                        let l = self.read_layout()?;
                        self.layout = Some(l);
                        l
                    }
                };
                let mut size = 0usize;
                let src = AMediaCodec_getOutputBuffer(self.codec, i, &mut size);
                let pic = if src.is_null() {
                    None
                } else {
                    let data = std::slice::from_raw_parts(src.add(info.offset.max(0) as usize), (info.size as usize).min(size));
                    if self.seen.is_none() {
                        if let Some(nv12) = super::interleaved(data, layout) {
                            let c = if nv12 { COLOR_NV12 } else { COLOR_I420 };
                            if c != layout.color {
                                eprintln!("[decode] MediaCodec said {:#x}, the pictures are {}", layout.color, if nv12 { "NV12" } else { "I420" });
                            }
                            self.seen = Some(c);
                        }
                    }
                    let layout = match self.seen {
                        Some(c) if layout.color == COLOR_I420 || layout.color == COLOR_NV12 => Layout { color: c, ..layout },
                        None if self.software && layout.color == COLOR_NV12 => Layout { color: COLOR_I420, ..layout },
                        _ => layout,
                    };
                    // an older picture not taken yet gives its buffer to this one
                    if let Some(old) = got.take() {
                        buf = old.data;
                    }
                    copy_out(data, layout, std::mem::take(&mut buf), color)
                };
                AMediaCodec_releaseOutputBuffer(self.codec, i, false);
                let Some(mut pic) = pic else {
                    let e = format!("colour format {:#x}", layout.color);
                    self.unusable = Some(e.clone());
                    return Err(e);
                };
                // its region, from its time
                let t = info.presentation_time_us as u64;
                while self.pending.front().is_some_and(|(p, _)| *p < t) {
                    self.pending.pop_front();
                }
                match self.pending.front() {
                    Some((p, r)) if *p == t => pic.region = *r,
                    other => eprintln!("[decode] MediaCodec picture at {t} µs: no region for it (next {:?})", other.map(|o| o.0)),
                }
                got = Some(pic);
            }
        }

        unsafe fn read_layout(&self) -> Result<Layout, String> {
            let f = AMediaCodec_getOutputFormat(self.codec);
            if f.is_null() {
                return Err("no output format".into());
            }
            let get = |k: &str| {
                let mut v = 0i32;
                AMediaFormat_getInt32(f, c(k).as_ptr(), &mut v).then_some(v)
            };
            let width = get("width").unwrap_or(0).max(0) as usize;
            let height = get("height").unwrap_or(0).max(0) as usize;
            let (left, top) = (get("crop-left").unwrap_or(0).max(0) as usize, get("crop-top").unwrap_or(0).max(0) as usize);
            let (cw, ch) = match (get("crop-right"), get("crop-bottom")) {
                (Some(r), Some(b)) => ((r + 1) as usize - left, (b + 1) as usize - top),
                _ => (width, height),
            };
            let l = Layout {
                color: match get("color-format").unwrap_or(0) {
                    COLOR_FLEXIBLE if self.software => COLOR_I420,
                    COLOR_FLEXIBLE => COLOR_NV12,
                    c => c,
                },
                width: cw,
                height: ch,
                stride: get("stride").map(|s| s as usize).filter(|s| *s >= width).unwrap_or(width),
                slice: get("slice-height").map(|s| s as usize).filter(|s| *s >= height).unwrap_or(height),
                crop: (left, top),
            };
            AMediaFormat_delete(f);
            eprintln!("[decode] MediaCodec output {}x{} stride {} slice {} colour {:#x}", l.width, l.height, l.stride, l.slice, l.color);
            if l.width == 0 || l.height == 0 {
                return Err("output size".into());
            }
            Ok(l)
        }
    }

    /// The codec's name (Android 9+; empty before).
    fn codec_name(codec: *mut c_void) -> String {
        type GetName = unsafe extern "C" fn(*mut c_void, *mut *mut c_char) -> i32;
        type ReleaseName = unsafe extern "C" fn(*mut c_void, *mut c_char);
        unsafe {
            let get = libc::dlsym(libc::RTLD_DEFAULT, c"AMediaCodec_getName".as_ptr());
            let release = libc::dlsym(libc::RTLD_DEFAULT, c"AMediaCodec_releaseName".as_ptr());
            if get.is_null() || release.is_null() {
                return String::new();
            }
            let (get, release): (GetName, ReleaseName) = (std::mem::transmute(get), std::mem::transmute(release));
            let mut name: *mut c_char = std::ptr::null_mut();
            if get(codec, &mut name) != 0 || name.is_null() {
                return String::new();
            }
            let s = std::ffi::CStr::from_ptr(name).to_string_lossy().into_owned();
            release(codec, name);
            s
        }
    }

    impl Drop for McDecoder {
        fn drop(&mut self) {
            self.close();
        }
    }

}

/// The codec's buffer → a picture of just the visible part, rows packed.
/// Whether the chroma of a 4:2:0 buffer is interleaved (NV12: U and V take turns, so
/// neighbouring bytes differ far more than bytes two apart) or planar (I420: neighbours
/// are the same channel). None while the picture has too little colour to tell.
pub(crate) fn interleaved(src: &[u8], l: Layout) -> Option<bool> {
    let at = l.stride * l.slice;
    let chroma = src.get(at..)?;
    let n = chroma.len().min(l.stride * l.slice / 2);
    let (mut d1, mut d2) = (0u64, 0u64);
    for i in (0..n.saturating_sub(2)).step_by(2) {
        d1 += chroma[i].abs_diff(chroma[i + 1]) as u64;
        d2 += chroma[i].abs_diff(chroma[i + 2]) as u64;
    }
    let samples = (n / 2).max(1) as u64;
    // a mean difference of half a level at least (a flat grey screen tells nothing)
    if d1.max(d2) * 2 < samples {
        return None;
    }
    Some(d1 > d2 * 2)
}

pub(crate) fn copy_out(src: &[u8], l: Layout, mut data: Vec<u8>, color: Color) -> Option<Picture> {
    let (w, h, s) = (l.width & !1, l.height & !1, l.stride);
    let (cx, cy) = (l.crop.0 & !1, l.crop.1 & !1);
    let (cw, ch) = (w / 2, h / 2);
    let row = |off: usize, len: usize| src.get(off..off + len);
    data.clear();
    data.reserve(w * h * 3 / 2);
    for y in 0..h {
        data.extend_from_slice(row((cy + y) * s + cx, w)?);
    }
    let uv_at = s * l.slice;
    match l.color {
        COLOR_NV12 => {
            let uv_offset = data.len();
            for y in 0..ch {
                data.extend_from_slice(row(uv_at + (cy / 2 + y) * s + cx, w)?);
            }
            Some(Picture { width: w, height: h, planes: Planes::Nv12 { y_stride: w, uv_offset, uv_stride: w }, data, color, region: super::roi::FULL })
        }
        COLOR_I420 => {
            let cs = s / 2;
            let v_at = uv_at + cs * (l.slice / 2);
            let u_offset = data.len();
            for y in 0..ch {
                data.extend_from_slice(row(uv_at + (cy / 2 + y) * cs + cx / 2, cw)?);
            }
            let v_offset = data.len();
            for y in 0..ch {
                data.extend_from_slice(row(v_at + (cy / 2 + y) * cs + cx / 2, cw)?);
            }
            Some(Picture { width: w, height: h, planes: Planes::I420 { y_stride: w, u_offset, v_offset, c_stride: cw }, data, color, region: super::roi::FULL })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_cropped_and_packed() {
        // 4x2 visible in a 6-wide, 4-high NV12 buffer, cropped at (2, 0)
        let (s, slice) = (6usize, 4usize);
        let mut src = vec![0u8; s * slice * 3 / 2];
        for y in 0..2 {
            for x in 0..4 {
                src[y * s + 2 + x] = (10 * y + x) as u8;
            }
        }
        for x in 0..4 {
            src[s * slice + 2 + x] = 100 + x as u8;
        }
        let l = Layout { color: COLOR_NV12, width: 4, height: 2, stride: s, slice, crop: (2, 0) };
        let p = copy_out(&src, l, Vec::new(), Color::default()).unwrap();
        assert_eq!(&p.data[..8], &[0, 1, 2, 3, 10, 11, 12, 13]);
        assert_eq!(&p.data[8..], &[100, 101, 102, 103]);
        // the chroma's layout from the bytes: U,V turns (NV12) or a plane of each (I420)
        let mut nv = vec![16u8; 8 * 4 * 3 / 2];
        for (i, b) in nv[32..].iter_mut().enumerate() {
            *b = if i % 2 == 0 { 90 } else { 240 };
        }
        let l8 = Layout { color: COLOR_NV12, width: 8, height: 4, stride: 8, slice: 4, crop: (0, 0) };
        assert_eq!(interleaved(&nv, l8), Some(true));
        let mut pl = vec![16u8; 8 * 4 * 3 / 2];
        for (i, b) in pl[32..].iter_mut().enumerate() {
            *b = if i < 8 { 90 } else { 240 };
        }
        assert_eq!(interleaved(&pl, l8), Some(false));
        assert_eq!(interleaved(&vec![128u8; 48], l8), None);
        // an unknown colour format: None (decode.rs falls back to OpenH264)
        assert!(copy_out(&src, Layout { color: 0x7FA3_0C04, ..l }, Vec::new(), Color::default()).is_none());
    }
}
