//! The slice of the Video4Linux2 kernel interface TailCam uses.
//!
//! Hand-written from `linux/videodev2.h` rather than generated, so the build
//! needs no C toolchain or kernel headers and cross-compiles to a Raspberry
//! Pi as it is. The structures are kernel ABI and do not change. Each request
//! code embeds the size of its structure, so a layout mistake changes the
//! code; the tests pin the codes to the values in the kernel headers.

#![allow(non_camel_case_types)]

use std::mem::size_of;

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const MEMORY_MMAP: u32 = 1;
pub const FIELD_ANY: u32 = 0;

pub const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const CAP_STREAMING: u32 = 0x0400_0000;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;

pub const FRMSIZE_TYPE_DISCRETE: u32 = 1;
pub const FRMIVAL_TYPE_DISCRETE: u32 = 1;

pub const CTRL_FLAG_DISABLED: u32 = 0x0001;
pub const CTRL_FLAG_READ_ONLY: u32 = 0x0004;
pub const CTRL_FLAG_INACTIVE: u32 = 0x0010;
pub const CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;

pub const CTRL_TYPE_INTEGER: u32 = 1;
pub const CTRL_TYPE_BOOLEAN: u32 = 2;
pub const CTRL_TYPE_MENU: u32 = 3;
pub const CTRL_TYPE_BUTTON: u32 = 4;
pub const CTRL_TYPE_CTRL_CLASS: u32 = 6;
pub const CTRL_TYPE_INTEGER_MENU: u32 = 9;

pub const CID_BRIGHTNESS: u32 = 0x0098_0900;
pub const CID_CONTRAST: u32 = 0x0098_0901;
pub const CID_SATURATION: u32 = 0x0098_0902;

/// A pixel format code from four characters, as `v4l2_fourcc`.
pub const fn fourcc(code: &[u8; 4]) -> u32 {
    code[0] as u32 | (code[1] as u32) << 8 | (code[2] as u32) << 16 | (code[3] as u32) << 24
}

pub fn fourcc_name(code: u32) -> String {
    let text: String = code
        .to_le_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { ' ' })
        .collect();
    let text = text.trim().to_string();
    if text.is_empty() {
        code.to_string()
    } else {
        text
    }
}

pub const PIX_FMT_MJPEG: u32 = fourcc(b"MJPG");
pub const PIX_FMT_JPEG: u32 = fourcc(b"JPEG");
pub const PIX_FMT_YUYV: u32 = fourcc(b"YUYV");
pub const PIX_FMT_UYVY: u32 = fourcc(b"UYVY");
pub const PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const PIX_FMT_RGB24: u32 = fourcc(b"RGB3");
pub const PIX_FMT_BGR24: u32 = fourcc(b"BGR3");
pub const PIX_FMT_GREY: u32 = fourcc(b"GREY");

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_fmtdesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_pix_format {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// The kernel's union also holds structures with pointers in them, which is
/// what gives it pointer alignment (and `v4l2_format` its padding).
#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_format_union {
    pub pix: v4l2_pix_format,
    pub raw_data: [u8; 200],
    pub align: *mut libc::c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_format {
    pub type_: u32,
    pub fmt: v4l2_format_union,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_buffer_m {
    pub offset: u32,
    pub userptr: libc::c_ulong,
    pub planes: *mut libc::c_void,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: libc::timeval,
    pub timecode: v4l2_timecode,
    pub sequence: u32,
    pub memory: u32,
    pub m: v4l2_buffer_m,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_fract {
    pub numerator: u32,
    pub denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_captureparm {
    pub capability: u32,
    pub capturemode: u32,
    pub timeperframe: v4l2_fract,
    pub extendedmode: u32,
    pub readbuffers: u32,
    pub reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_streamparm_union {
    pub capture: v4l2_captureparm,
    pub raw_data: [u8; 200],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_streamparm {
    pub type_: u32,
    pub parm: v4l2_streamparm_union,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_frmsize_stepwise {
    pub min_width: u32,
    pub max_width: u32,
    pub step_width: u32,
    pub min_height: u32,
    pub max_height: u32,
    pub step_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_frmsizeenum {
    pub index: u32,
    pub pixel_format: u32,
    pub type_: u32,
    /// Discrete sizes use only the first two fields: width and height.
    pub size: v4l2_frmsize_stepwise,
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_frmivalenum {
    pub index: u32,
    pub pixel_format: u32,
    pub width: u32,
    pub height: u32,
    pub type_: u32,
    /// Discrete intervals use only the first: min, then max, then step.
    pub interval: [v4l2_fract; 3],
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_queryctrl {
    pub id: u32,
    pub type_: u32,
    pub name: [u8; 32],
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default_value: i32,
    pub flags: u32,
    pub reserved: [u32; 2],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct v4l2_querymenu {
    pub id: u32,
    pub index: u32,
    /// A name for a menu control; the first eight bytes hold a 64-bit value
    /// for an integer menu.
    pub name: [u8; 32],
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_control {
    pub id: u32,
    pub value: i32,
}

// Request codes: direction, size, type 'V', number. This encoding is the
// generic one (x86, ARM, RISC-V); MIPS, PowerPC and SPARC use another and
// are not supported.
const WRITE: u32 = 1;
const READ: u32 = 2;

const fn request<T>(direction: u32, number: u32) -> libc::c_ulong {
    ((direction << 30) | ((size_of::<T>() as u32) << 16) | ((b'V' as u32) << 8) | number)
        as libc::c_ulong
}

pub const VIDIOC_QUERYCAP: libc::c_ulong = request::<v4l2_capability>(READ, 0);
pub const VIDIOC_ENUM_FMT: libc::c_ulong = request::<v4l2_fmtdesc>(READ | WRITE, 2);
pub const VIDIOC_G_FMT: libc::c_ulong = request::<v4l2_format>(READ | WRITE, 4);
pub const VIDIOC_S_FMT: libc::c_ulong = request::<v4l2_format>(READ | WRITE, 5);
pub const VIDIOC_REQBUFS: libc::c_ulong = request::<v4l2_requestbuffers>(READ | WRITE, 8);
pub const VIDIOC_QUERYBUF: libc::c_ulong = request::<v4l2_buffer>(READ | WRITE, 9);
pub const VIDIOC_QBUF: libc::c_ulong = request::<v4l2_buffer>(READ | WRITE, 15);
pub const VIDIOC_DQBUF: libc::c_ulong = request::<v4l2_buffer>(READ | WRITE, 17);
pub const VIDIOC_STREAMON: libc::c_ulong = request::<libc::c_int>(WRITE, 18);
pub const VIDIOC_STREAMOFF: libc::c_ulong = request::<libc::c_int>(WRITE, 19);
pub const VIDIOC_G_PARM: libc::c_ulong = request::<v4l2_streamparm>(READ | WRITE, 21);
pub const VIDIOC_S_PARM: libc::c_ulong = request::<v4l2_streamparm>(READ | WRITE, 22);
pub const VIDIOC_G_CTRL: libc::c_ulong = request::<v4l2_control>(READ | WRITE, 27);
pub const VIDIOC_S_CTRL: libc::c_ulong = request::<v4l2_control>(READ | WRITE, 28);
pub const VIDIOC_QUERYCTRL: libc::c_ulong = request::<v4l2_queryctrl>(READ | WRITE, 36);
pub const VIDIOC_QUERYMENU: libc::c_ulong = request::<v4l2_querymenu>(READ | WRITE, 37);
pub const VIDIOC_ENUM_FRAMESIZES: libc::c_ulong = request::<v4l2_frmsizeenum>(READ | WRITE, 74);
pub const VIDIOC_ENUM_FRAMEINTERVALS: libc::c_ulong = request::<v4l2_frmivalenum>(READ | WRITE, 75);

/// A NUL-padded byte field as text.
pub fn text(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values in `linux/videodev2.h`, which do not depend on word size.
    #[test]
    fn request_codes_that_are_the_same_everywhere() {
        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(VIDIOC_ENUM_FMT, 0xC040_5602);
        assert_eq!(VIDIOC_REQBUFS, 0xC014_5608);
        assert_eq!(VIDIOC_STREAMON, 0x4004_5612);
        assert_eq!(VIDIOC_STREAMOFF, 0x4004_5613);
        assert_eq!(VIDIOC_G_PARM, 0xC0CC_5615);
        assert_eq!(VIDIOC_S_PARM, 0xC0CC_5616);
        assert_eq!(VIDIOC_G_CTRL, 0xC008_561B);
        assert_eq!(VIDIOC_S_CTRL, 0xC008_561C);
        assert_eq!(VIDIOC_QUERYCTRL, 0xC044_5624);
        assert_eq!(VIDIOC_QUERYMENU, 0xC02C_5625);
        assert_eq!(VIDIOC_ENUM_FRAMESIZES, 0xC02C_564A);
        assert_eq!(VIDIOC_ENUM_FRAMEINTERVALS, 0xC034_564B);
    }

    /// These two structures hold a pointer or a `timeval`, so their size
    /// follows the word size.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn request_codes_on_64_bit() {
        assert_eq!(VIDIOC_G_FMT, 0xC0D0_5604);
        assert_eq!(VIDIOC_S_FMT, 0xC0D0_5605);
        assert_eq!(VIDIOC_QUERYBUF, 0xC058_5609);
        assert_eq!(VIDIOC_QBUF, 0xC058_560F);
        assert_eq!(VIDIOC_DQBUF, 0xC058_5611);
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn request_codes_on_32_bit() {
        assert_eq!(VIDIOC_G_FMT, 0xC0CC_5604);
        assert_eq!(VIDIOC_S_FMT, 0xC0CC_5605);
        assert_eq!(VIDIOC_QUERYBUF, 0xC044_5609);
        assert_eq!(VIDIOC_QBUF, 0xC044_560F);
        assert_eq!(VIDIOC_DQBUF, 0xC044_5611);
    }

    #[test]
    fn field_offsets_the_code_relies_on() {
        assert_eq!(std::mem::offset_of!(v4l2_capability, capabilities), 84);
        assert_eq!(std::mem::offset_of!(v4l2_capability, device_caps), 88);
        assert_eq!(size_of::<v4l2_pix_format>(), 48);
        assert_eq!(size_of::<v4l2_captureparm>(), 40);
        assert_eq!(std::mem::offset_of!(v4l2_frmivalenum, interval), 20);
        assert_eq!(std::mem::offset_of!(v4l2_frmsizeenum, size), 12);
    }

    #[test]
    fn fourcc_codes() {
        assert_eq!(PIX_FMT_MJPEG, 0x4750_4A4D);
        assert_eq!(PIX_FMT_YUYV, 0x5659_5559);
        assert_eq!(fourcc_name(PIX_FMT_MJPEG), "MJPG");
        assert_eq!(fourcc_name(fourcc(b"Y8  ")), "Y8");
        assert_eq!(fourcc_name(0), "0");
        assert_eq!(text(b"UVC Camera\0\0\0junk"), "UVC Camera");
    }
}
