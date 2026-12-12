//! The extension unit through the kernel's camera driver (UVCIOC_CTRL_QUERY): needs no more than access to
//! /dev/videoN and works while another handle streams.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;

const UNIT: u8 = 4;
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;
/// _IOWR('u', 0x21, struct uvc_xu_control_query)
const UVCIOC_CTRL_QUERY: u32 =
    0xC000_0000 | ((size_of::<XuQuery>() as u32) << 16) | ((b'u' as u32) << 8) | 0x21;
/// The device makes selectors 2-4 as long as the current mode's number, and the kernel keeps the length it saw
/// on first use until a replug. So selector 2 is always touched in mode 2 and selector 3 in mode 4.
pub const WRITE_LEN: usize = 4;
const ADDRESS_LEN: usize = 2;

#[repr(C)]
struct XuQuery {
    unit: u8,
    selector: u8,
    query: u8,
    size: u16,
    data: *mut u8,
}

pub struct Bus(File);

impl Bus {
    /// `id` starts with the camera's device node, as `capture::list_devices` writes it.
    pub fn open(id: &str) -> anyhow::Result<Self> {
        let node = id.split_whitespace().next().unwrap_or_default();
        anyhow::ensure!(node.starts_with("/dev/"), "unexpected camera id {id}");
        Ok(Self(OpenOptions::new().read(true).write(true).open(node)?))
    }

    fn query(&self, selector: u8, query: u8, data: &mut [u8]) -> anyhow::Result<()> {
        let mut q = XuQuery {
            unit: UNIT,
            selector,
            query,
            size: data.len() as u16,
            data: data.as_mut_ptr(),
        };
        // SAFETY: the struct matches the kernel's layout, and `data` outlives the call with the length given.
        let r = unsafe { libc::ioctl(self.0.as_raw_fd(), UVCIOC_CTRL_QUERY as _, &mut q) };
        if r >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOBUFS) {
            anyhow::bail!("the system remembers a wrong command length, replug the scanner");
        }
        Err(e.into())
    }

    pub fn set(&self, sel: u8, bytes: &[u8]) -> anyhow::Result<()> {
        self.query(sel, SET_CUR, &mut bytes.to_vec())
    }

    /// The scanner answers with one byte; the kernel still wants the remembered length.
    pub fn get(&self, sel: u8) -> anyhow::Result<u8> {
        let mut v = [0u8; ADDRESS_LEN];
        self.query(sel, GET_CUR, &mut v)?;
        Ok(v[0])
    }
}
