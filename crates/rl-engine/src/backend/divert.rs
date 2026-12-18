//! Raw WinDivert handle wrapper.
//!
//! The higher-level `windivert` crate only exposes `shutdown`/`close` through
//! `&mut self`, which cannot be called once the handle is shared between the
//! capture and drainer threads behind an `Arc`.  The sys-layer API takes a
//! plain `HANDLE` by value, so a shutdown (to wake a blocked `recv`) and a close
//! can be issued from any thread.  That is what lets the shaping handle be
//! opened and closed on demand without leaving packets stuck in the driver.

use std::ffi::CString;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use windivert_sys as sys;
use windows048::Win32::Foundation::HANDLE;

/// A WinDivert handle whose lifetime is managed explicitly.
///
/// `HANDLE` is just an `isize`; sharing the raw value across threads is safe as
/// long as `shutdown()` is called before `close()` while a `recv` is blocked.
pub struct DivertHandle {
    handle: HANDLE,
    /// Cleared by shutdown() so capture loops observe it (recv is interrupted
    /// with NoData once shut down).
    alive: AtomicBool,
}

// The WinDivert C API documents handles as thread-safe for concurrent
// recv/send; shutdown/close are coordinated by the shaper supervisor.
unsafe impl Send for DivertHandle {}
unsafe impl Sync for DivertHandle {}

impl DivertHandle {
    /// Open a network-layer handle with the given filter, priority and flags.
    pub fn network(filter: &str, priority: i16, flags: sys::WinDivertFlags) -> Result<Self, io::Error> {
        let filter = CString::new(filter).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "filter contains NUL"))?;
        let handle = unsafe {
            sys::WinDivertOpen(filter.as_ptr(), sys::WinDivertLayer::Network, priority, flags)
        };
        if handle.0 == 0 || handle.0 == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, alive: AtomicBool::new(true) })
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Receive one packet. Returns the captured length and its address.
    pub fn recv(&self, buf: &mut [u8]) -> Result<(usize, sys::address::WINDIVERT_ADDRESS), io::Error> {
        let mut len = 0u32;
        let mut addr = sys::address::WINDIVERT_ADDRESS::default();
        let ok = unsafe {
            sys::WinDivertRecv(
                self.handle,
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                buf.len() as u32,
                &mut len,
                &mut addr,
            )
        };
        if !ok.as_bool() {
            return Err(io::Error::last_os_error());
        }
        Ok((len as usize, addr))
    }

    /// Re-inject a packet through this same handle.
    pub fn send(&self, addr: &sys::address::WINDIVERT_ADDRESS, data: &[u8]) -> Result<(), io::Error> {
        let mut sent = 0u32;
        let ok = unsafe {
            sys::WinDivertSend(
                self.handle,
                data.as_ptr() as *const std::ffi::c_void,
                data.len() as u32,
                &mut sent,
                addr,
            )
        };
        if !ok.as_bool() {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Recalculate IPv4/IPv6 + TCP/UDP checksums for a captured packet before
    /// it is re-injected (offloaded checksums are often incomplete).
    pub fn recalculate_checksums(packet: &mut Packet) -> Result<(), io::Error> {
        let ok = unsafe {
            sys::WinDivertHelperCalcChecksums(
                packet.data.as_mut_ptr() as *mut std::ffi::c_void,
                packet.data.len() as u32,
                &mut packet.addr,
                sys::ChecksumFlags::new(),
            )
        };
        if !ok.as_bool() {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wake any thread blocked in `recv`/`send` on this handle.
    pub fn shutdown(&self) {
        self.alive.store(false, Ordering::Relaxed);
        unsafe {
            sys::WinDivertShutdown(self.handle, sys::WinDivertShutdownMode::Both);
        }
    }

    /// Set a queue parameter (length / time / size).
    pub fn set_param(&self, param: sys::WinDivertParam, value: u64) {
        unsafe {
            sys::WinDivertSetParam(self.handle, param, value);
        }
    }
}

impl Drop for DivertHandle {
    fn drop(&mut self) {
        unsafe {
            sys::WinDivertClose(self.handle);
        }
    }
}

/// Owned captured packet. The `windivert` crate's `WinDivertPacket<'static>`
/// would tie us to a borrow of its own handle wrapper; keeping the bytes plus
/// the raw address lets the queue and the handle be managed independently.
pub struct Packet {
    pub addr: sys::address::WINDIVERT_ADDRESS,
    pub data: Vec<u8>,
}

impl Packet {
    pub fn outbound(&self) -> bool {
        self.addr.outbound()
    }
}
