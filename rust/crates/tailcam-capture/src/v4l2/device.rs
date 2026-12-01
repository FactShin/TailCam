//! A Video4Linux2 capture device: the unsafe part, behind a safe interface.
//!
//! Every `unsafe` block in TailCam's capture path is in this file. Each one
//! passes the kernel a pointer to a structure this code owns, of the size the
//! request code declares; the kernel fills it in and nothing is read from it
//! unless the call returned success.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use super::sys::*;

/// One memory-mapped driver buffer.
struct Mapping {
    start: *mut libc::c_void,
    length: usize,
}

// The mapping is plain memory owned by this struct and used from the one
// capture thread that owns the `Device`.
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `start` and `length` are exactly what mmap returned.
        unsafe {
            libc::munmap(self.start, self.length);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Capabilities {
    pub driver: String,
    pub card: String,
    pub bus_info: String,
    /// The capabilities of this node (not of the whole device).
    pub effective: u32,
}

impl Capabilities {
    pub fn can_capture(&self) -> bool {
        self.effective & CAP_VIDEO_CAPTURE != 0
    }

    pub fn can_stream(&self) -> bool {
        self.effective & CAP_STREAMING != 0
    }
}

/// What the driver agreed to deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub pixelformat: u32,
    pub width: u32,
    pub height: u32,
    pub bytesperline: u32,
}

/// One frame size a pixel format supports, with its frame rates.
#[derive(Debug, Clone, PartialEq)]
pub struct Mode {
    pub pixelformat: u32,
    pub description: String,
    pub width: u32,
    pub height: u32,
    /// Frames per second, highest first. Empty if the driver does not say.
    pub rates: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Control {
    pub id: u32,
    pub name: String,
    /// `integer`, `boolean`, `menu`, `integer_menu` or `button`.
    pub kind: &'static str,
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default: i32,
    pub value: Option<i32>,
    /// False while another setting (an "auto" mode) holds this one.
    pub active: bool,
    pub read_only: bool,
    /// For a menu: `(value, label)`.
    pub menu: Vec<(i32, String)>,
}

pub struct Device {
    fd: OwnedFd,
    buffers: Vec<Mapping>,
    streaming: bool,
}

fn zeroed<T: Copy>() -> T {
    // SAFETY: only used for the plain-data kernel structures in `sys`, for
    // which all-zero bytes are a valid value.
    unsafe { std::mem::zeroed() }
}

/// The capture-capability test applied to a node's capability words.
///
/// `device_caps` describes this node when the `DEVICE_CAPS` bit is set in
/// the device-wide field; otherwise the device-wide field is all there is.
pub fn caps_have_capture(capabilities: u32, device_caps: u32) -> bool {
    let effective = if capabilities & CAP_DEVICE_CAPS != 0 { device_caps } else { capabilities };
    effective & CAP_VIDEO_CAPTURE != 0
}

impl Device {
    pub fn open(path: &Path, write: bool) -> io::Result<Self> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let flags =
            if write { libc::O_RDWR } else { libc::O_RDONLY } | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a descriptor this call just opened and nothing else owns.
        Ok(Self { fd: unsafe { OwnedFd::from_raw_fd(fd) }, buffers: Vec::new(), streaming: false })
    }

    fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// One ioctl, retried if a signal interrupts it.
    fn ioctl<T>(&self, request: libc::c_ulong, argument: &mut T) -> io::Result<()> {
        loop {
            // SAFETY: `argument` is a live, exclusively borrowed structure of
            // the type whose size `request` encodes.
            let result = unsafe { libc::ioctl(self.raw(), request as _, argument as *mut T) };
            if result >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub fn capabilities(&self) -> io::Result<Capabilities> {
        let mut caps: v4l2_capability = zeroed();
        self.ioctl(VIDIOC_QUERYCAP, &mut caps)?;
        Ok(Capabilities {
            driver: text(&caps.driver),
            card: text(&caps.card),
            bus_info: text(&caps.bus_info),
            effective: if caps.capabilities & CAP_DEVICE_CAPS != 0 {
                caps.device_caps
            } else {
                caps.capabilities
            },
        })
    }

    /// Ask for a format. The driver answers with what it will actually
    /// deliver, which can be a different size or a different pixel format.
    /// With no size, the driver's current size is kept.
    pub fn set_format(
        &self,
        pixelformat: Option<u32>,
        size: Option<(u32, u32)>,
    ) -> io::Result<Format> {
        let mut format: v4l2_format = zeroed();
        format.type_ = BUF_TYPE_VIDEO_CAPTURE;
        self.ioctl(VIDIOC_G_FMT, &mut format)?;
        if pixelformat.is_some() || size.is_some() {
            // SAFETY: the capture type selects the `pix` member, which G_FMT
            // just filled in.
            let pix = unsafe { &mut format.fmt.pix };
            if let Some(code) = pixelformat {
                pix.pixelformat = code;
            }
            if let Some((width, height)) = size {
                pix.width = width;
                pix.height = height;
            }
            pix.field = FIELD_ANY;
            pix.bytesperline = 0;
            pix.sizeimage = 0;
            self.ioctl(VIDIOC_S_FMT, &mut format)?;
        }
        // SAFETY: as above; S_FMT wrote the negotiated values back.
        let pix = unsafe { format.fmt.pix };
        Ok(Format {
            pixelformat: pix.pixelformat,
            width: pix.width,
            height: pix.height,
            bytesperline: pix.bytesperline,
        })
    }

    /// Ask for a frame rate. Best effort: many drivers ignore it.
    pub fn set_frame_rate(&self, fps: u32) -> Option<f64> {
        let mut parm: v4l2_streamparm = zeroed();
        parm.type_ = BUF_TYPE_VIDEO_CAPTURE;
        parm.parm.capture = zeroed();
        parm.parm.capture.timeperframe = v4l2_fract { numerator: 1, denominator: fps.max(1) };
        self.ioctl(VIDIOC_S_PARM, &mut parm).ok()?;
        // SAFETY: the capture type selects the `capture` member.
        let interval = unsafe { parm.parm.capture.timeperframe };
        (interval.numerator > 0)
            .then(|| f64::from(interval.denominator) / f64::from(interval.numerator))
    }

    /// Map driver buffers, queue them all and start the stream.
    pub fn start(&mut self, count: u32) -> io::Result<()> {
        let mut request: v4l2_requestbuffers = zeroed();
        request.count = count;
        request.type_ = BUF_TYPE_VIDEO_CAPTURE;
        request.memory = MEMORY_MMAP;
        self.ioctl(VIDIOC_REQBUFS, &mut request)?;
        if request.count == 0 {
            return Err(io::Error::other("the driver granted no buffers"));
        }
        for index in 0..request.count {
            let mut buffer: v4l2_buffer = zeroed();
            buffer.type_ = BUF_TYPE_VIDEO_CAPTURE;
            buffer.memory = MEMORY_MMAP;
            buffer.index = index;
            self.ioctl(VIDIOC_QUERYBUF, &mut buffer)?;
            // SAFETY: for MMAP buffers the driver filled in `m.offset`.
            let offset = unsafe { buffer.m.offset };
            // SAFETY: a fresh shared mapping of `length` bytes of this
            // device, at the offset the driver named for this buffer.
            let start = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    buffer.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    self.raw(),
                    offset as libc::off_t,
                )
            };
            if start == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            self.buffers.push(Mapping { start, length: buffer.length as usize });
            self.queue(index)?;
        }
        let mut kind = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
        // STREAMON is where a Raspberry Pi with two webcams on one USB 2.0
        // bus fails with ENOSPC: the format must already be set by now.
        self.ioctl(VIDIOC_STREAMON, &mut kind)?;
        self.streaming = true;
        Ok(())
    }

    fn queue(&self, index: u32) -> io::Result<()> {
        let mut buffer: v4l2_buffer = zeroed();
        buffer.type_ = BUF_TYPE_VIDEO_CAPTURE;
        buffer.memory = MEMORY_MMAP;
        buffer.index = index;
        self.ioctl(VIDIOC_QBUF, &mut buffer)
    }

    /// Wait until a frame is ready. False on timeout.
    fn wait_readable(&self, timeout: Duration) -> io::Result<bool> {
        let mut poll = libc::pollfd { fd: self.raw(), events: libc::POLLIN, revents: 0 };
        let millis = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        loop {
            // SAFETY: `poll` is one valid pollfd and the count says so.
            let ready = unsafe { libc::poll(&mut poll, 1, millis) };
            if ready > 0 {
                if poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    return Err(io::Error::other("device error (unplugged?)"));
                }
                return Ok(true);
            }
            if ready == 0 {
                return Ok(false);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn dequeue(&self) -> io::Result<Option<(u32, usize)>> {
        let mut buffer: v4l2_buffer = zeroed();
        buffer.type_ = BUF_TYPE_VIDEO_CAPTURE;
        buffer.memory = MEMORY_MMAP;
        match self.ioctl(VIDIOC_DQBUF, &mut buffer) {
            Ok(()) => Ok(Some((buffer.index, buffer.bytesused as usize))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Dequeue the newest frame the driver has, waiting up to `timeout` for
    /// one. Frames older than the newest go back to the driver unread, so a
    /// slow moment never becomes latency. `None` is a timeout.
    fn take_newest(&self, timeout: Duration) -> io::Result<Option<(u32, usize)>> {
        if !self.wait_readable(timeout)? {
            return Ok(None);
        }
        let Some(mut newest) = self.dequeue()? else { return Ok(None) };
        while let Some(newer) = self.dequeue()? {
            self.queue(newest.0)?;
            newest = newer;
        }
        Ok(Some(newest))
    }

    /// Read the newest frame. `use_frame` sees the frame's bytes while the
    /// driver's buffer is still held. `Ok(None)` is a timeout.
    pub fn read_frame<T>(
        &self,
        timeout: Duration,
        use_frame: impl FnOnce(&[u8]) -> T,
    ) -> io::Result<Option<T>> {
        let Some((index, used)) = self.take_newest(timeout)? else { return Ok(None) };
        let result = self.buffers.get(index as usize).map(|mapping| {
            // SAFETY: the mapping is `length` bytes long, the driver wrote
            // `used` of them, and it will not touch this buffer again until
            // it is queued below.
            let bytes = unsafe {
                std::slice::from_raw_parts(mapping.start as *const u8, used.min(mapping.length))
            };
            use_frame(bytes)
        });
        self.queue(index)?;
        Ok(result)
    }

    /// Advance the device by one frame without reading it (idle mode).
    /// False on timeout.
    pub fn skip_frame(&self, timeout: Duration) -> io::Result<bool> {
        match self.take_newest(timeout)? {
            Some((index, _)) => self.queue(index).map(|()| true),
            None => Ok(false),
        }
    }

    pub fn stop(&mut self) {
        if self.streaming {
            let mut kind = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
            let _ = self.ioctl(VIDIOC_STREAMOFF, &mut kind);
            self.streaming = false;
        }
        self.buffers.clear();
        // Release the driver's buffers so the next format change is allowed.
        let mut request: v4l2_requestbuffers = zeroed();
        request.type_ = BUF_TYPE_VIDEO_CAPTURE;
        request.memory = MEMORY_MMAP;
        let _ = self.ioctl(VIDIOC_REQBUFS, &mut request);
    }

    /// Every pixel format and frame size the device offers.
    pub fn modes(&self) -> Vec<Mode> {
        let mut modes = Vec::new();
        for format_index in 0..64 {
            let mut desc: v4l2_fmtdesc = zeroed();
            desc.index = format_index;
            desc.type_ = BUF_TYPE_VIDEO_CAPTURE;
            if self.ioctl(VIDIOC_ENUM_FMT, &mut desc).is_err() {
                break;
            }
            for size_index in 0..256 {
                let mut size: v4l2_frmsizeenum = zeroed();
                size.index = size_index;
                size.pixel_format = desc.pixelformat;
                if self.ioctl(VIDIOC_ENUM_FRAMESIZES, &mut size).is_err() {
                    break;
                }
                // A discrete size is (width, height); a range is reported by
                // its largest size, which is the one worth offering.
                let (width, height) = if size.type_ == FRMSIZE_TYPE_DISCRETE {
                    (size.size.min_width, size.size.max_width)
                } else {
                    (size.size.max_width, size.size.max_height)
                };
                modes.push(Mode {
                    pixelformat: desc.pixelformat,
                    description: text(&desc.description),
                    width,
                    height,
                    rates: self.rates(desc.pixelformat, width, height),
                });
                if size.type_ != FRMSIZE_TYPE_DISCRETE {
                    break;
                }
            }
        }
        modes
    }

    fn rates(&self, pixelformat: u32, width: u32, height: u32) -> Vec<f64> {
        let mut rates = Vec::new();
        for index in 0..64 {
            let mut interval: v4l2_frmivalenum = zeroed();
            interval.index = index;
            interval.pixel_format = pixelformat;
            interval.width = width;
            interval.height = height;
            if self.ioctl(VIDIOC_ENUM_FRAMEINTERVALS, &mut interval).is_err() {
                break;
            }
            // For a range, the first entry is the shortest interval.
            let fract = interval.interval[0];
            if fract.numerator > 0 {
                let fps = f64::from(fract.denominator) / f64::from(fract.numerator);
                rates.push((fps * 100.0).round() / 100.0);
            }
            if interval.type_ != FRMIVAL_TYPE_DISCRETE {
                break;
            }
        }
        rates.sort_by(|a, b| b.total_cmp(a));
        rates.dedup();
        rates
    }

    pub fn control_value(&self, id: u32) -> Option<i32> {
        let mut control = v4l2_control { id, value: 0 };
        self.ioctl(VIDIOC_G_CTRL, &mut control).ok().map(|()| control.value)
    }

    pub fn set_control(&self, id: u32, value: i32) -> io::Result<()> {
        let mut control = v4l2_control { id, value };
        self.ioctl(VIDIOC_S_CTRL, &mut control)
    }

    fn describe(&self, query: &v4l2_queryctrl) -> Option<Control> {
        let kind = match query.type_ {
            CTRL_TYPE_INTEGER => "integer",
            CTRL_TYPE_BOOLEAN => "boolean",
            CTRL_TYPE_MENU => "menu",
            CTRL_TYPE_INTEGER_MENU => "integer_menu",
            CTRL_TYPE_BUTTON => "button",
            _ => return None,
        };
        if query.flags & CTRL_FLAG_DISABLED != 0 {
            return None;
        }
        let mut menu = Vec::new();
        if matches!(query.type_, CTRL_TYPE_MENU | CTRL_TYPE_INTEGER_MENU) {
            for index in query.minimum..=query.maximum {
                let mut item: v4l2_querymenu = zeroed();
                item.id = query.id;
                item.index = index as u32;
                if self.ioctl(VIDIOC_QUERYMENU, &mut item).is_err() {
                    continue; // menus may have gaps
                }
                let name = item.name;
                let label = if query.type_ == CTRL_TYPE_MENU {
                    text(&name)
                } else {
                    let mut value = [0u8; 8];
                    value.copy_from_slice(&name[..8]);
                    i64::from_ne_bytes(value).to_string()
                };
                menu.push((index, label));
            }
        }
        Some(Control {
            id: query.id,
            name: text(&query.name),
            kind,
            minimum: query.minimum,
            maximum: query.maximum,
            step: query.step,
            default: query.default_value,
            value: if kind == "button" { None } else { self.control_value(query.id) },
            active: query.flags & CTRL_FLAG_INACTIVE == 0,
            read_only: query.flags & CTRL_FLAG_READ_ONLY != 0,
            menu,
        })
    }

    pub fn query_control(&self, id: u32) -> Option<Control> {
        let mut query: v4l2_queryctrl = zeroed();
        query.id = id;
        self.ioctl(VIDIOC_QUERYCTRL, &mut query).ok()?;
        self.describe(&query)
    }

    /// Every adjustable control the device has: brightness, exposure, focus,
    /// white balance and whatever else its driver exposes.
    pub fn controls(&self) -> Vec<Control> {
        let mut controls = Vec::new();
        let mut id = CTRL_FLAG_NEXT_CTRL;
        // Bounded: a misbehaving driver must not loop this forever.
        for _ in 0..512 {
            let mut query: v4l2_queryctrl = zeroed();
            query.id = id;
            if self.ioctl(VIDIOC_QUERYCTRL, &mut query).is_err() {
                break;
            }
            if query.type_ != CTRL_TYPE_CTRL_CLASS {
                controls.extend(self.describe(&query));
            }
            id = query.id | CTRL_FLAG_NEXT_CTRL;
        }
        controls
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_capability_uses_the_node_field_when_present() {
        // A UVC camera's metadata node: the device captures, this node does not.
        let device_wide = CAP_VIDEO_CAPTURE | CAP_STREAMING | CAP_DEVICE_CAPS;
        assert!(!caps_have_capture(device_wide, 0x0080_0000));
        assert!(caps_have_capture(device_wide, CAP_VIDEO_CAPTURE | CAP_STREAMING));
        // Old drivers without the per-node field.
        assert!(caps_have_capture(CAP_VIDEO_CAPTURE, 0));
        assert!(!caps_have_capture(CAP_STREAMING, CAP_VIDEO_CAPTURE));
    }

    #[test]
    fn a_missing_device_is_an_error_not_a_panic() {
        let error = Device::open(Path::new("/dev/video-does-not-exist"), true).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_file_that_is_not_a_video_device_is_refused_by_the_kernel() {
        let device = Device::open(Path::new("/dev/null"), false).unwrap();
        assert!(device.capabilities().is_err());
        assert!(device.modes().is_empty());
        assert!(device.controls().is_empty());
        assert!(device.control_value(CID_BRIGHTNESS).is_none());
    }
}
