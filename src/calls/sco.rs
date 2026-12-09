//! SCO sockets: the voice links of a call. `bluer` and `tokio` have none, so this wraps the
//! kernel's Bluetooth SCO socket with libc and `AsyncFd`.

use std::{
    io,
    mem::{size_of, zeroed},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::Duration,
};

use bluer::Address;
use tokio::io::{unix::AsyncFd, Interest};

const BTPROTO_SCO: libc::c_int = 2;
const SOL_BLUETOOTH: libc::c_int = 274;
const BT_DEFER_SETUP: libc::c_int = 7;
const BT_VOICE: libc::c_int = 11;
const SOL_SCO: libc::c_int = 17;
const SCO_OPTIONS: libc::c_int = 1;

/// Voice settings: CVSD with 16-bit linear PCM from the host, or transparent data (mSBC frames).
pub const VOICE_CVSD: u16 = 0x0060;
pub const VOICE_TRANSPARENT: u16 = 0x0003;

#[repr(C)]
struct SockaddrSco {
    family: libc::sa_family_t,
    bdaddr: [u8; 6],
}

fn sockaddr(a: Address) -> SockaddrSco {
    let mut bdaddr = a.0;
    bdaddr.reverse(); // the kernel's bdaddr_t is little-endian
    SockaddrSco { family: libc::AF_BLUETOOTH as libc::sa_family_t, bdaddr }
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn new_socket() -> io::Result<OwnedFd> {
    let fd = cvt(unsafe {
        libc::socket(libc::AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, BTPROTO_SCO)
    })?;
    // SAFETY: a new descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Hand a socket to tokio's reactor.
fn register(fd: OwnedFd, interest: Interest) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: an OwnedFd stays open, and is the same descriptor, until the AsyncFd drops it.
    Ok(unsafe { AsyncFd::register_with_interest(fd, interest) }?)
}

fn bind(fd: &OwnedFd, local: Address) -> io::Result<()> {
    let sa = sockaddr(local);
    cvt(unsafe {
        libc::bind(fd.as_raw_fd(), &sa as *const _ as *const libc::sockaddr, size_of::<SockaddrSco>() as libc::socklen_t)
    })?;
    Ok(())
}

fn setopt<T>(fd: &OwnedFd, level: libc::c_int, name: libc::c_int, val: &T) -> io::Result<()> {
    cvt(unsafe {
        libc::setsockopt(fd.as_raw_fd(), level, name, val as *const T as *const libc::c_void, size_of::<T>() as libc::socklen_t)
    })?;
    Ok(())
}

/// Listens for voice links that the far end opens (a phone opens one for each call).
pub struct Listener(AsyncFd<OwnedFd>);

impl Listener {
    pub fn bind(local: Address) -> io::Result<Self> {
        let fd = new_socket()?;
        bind(&fd, local)?;
        // Let us choose the voice setting (codec) before the link is accepted.
        setopt(&fd, SOL_BLUETOOTH, BT_DEFER_SETUP, &1u32)?;
        cvt(unsafe { libc::listen(fd.as_raw_fd(), 5) })?;
        Ok(Self(register(fd, Interest::READABLE)?))
    }

    /// The next incoming link, not yet accepted: set its voice, then `authorize` or drop it.
    pub async fn accept(&self) -> io::Result<(Sco, Address)> {
        loop {
            let mut guard = self.0.readable().await?;
            let res = guard.try_io(|fd| {
                // SAFETY: plain C struct, filled in by accept4.
                let mut sa: SockaddrSco = unsafe { zeroed() };
                let mut len = size_of::<SockaddrSco>() as libc::socklen_t;
                let nfd = cvt(unsafe {
                    libc::accept4(
                        fd.as_raw_fd(),
                        &mut sa as *mut _ as *mut libc::sockaddr,
                        &mut len,
                        libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    )
                })?;
                Ok((unsafe { OwnedFd::from_raw_fd(nfd) }, sa.bdaddr))
            });
            match res {
                Ok(Ok((fd, mut bdaddr))) => {
                    bdaddr.reverse();
                    return Ok((Sco(register(fd, Interest::READABLE | Interest::WRITABLE)?), Address(bdaddr)));
                }
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }
}

/// One voice link.
pub struct Sco(AsyncFd<OwnedFd>);

impl Sco {
    /// Open a voice link to `remote` from the adapter `local`.
    pub async fn connect(local: Address, remote: Address, voice: u16) -> io::Result<Self> {
        let fd = new_socket()?;
        bind(&fd, local)?;
        setopt(&fd, SOL_BLUETOOTH, BT_VOICE, &voice)?;
        let sa = sockaddr(remote);
        let r = unsafe {
            libc::connect(fd.as_raw_fd(), &sa as *const _ as *const libc::sockaddr, size_of::<SockaddrSco>() as libc::socklen_t)
        };
        if r < 0 {
            let e = io::Error::last_os_error();
            if !matches!(e.raw_os_error(), Some(libc::EINPROGRESS) | Some(libc::EAGAIN)) {
                return Err(e);
            }
        }
        let sco = Self(register(fd, Interest::READABLE | Interest::WRITABLE)?);
        sco.connected().await?;
        Ok(sco)
    }

    /// Wait until the link is up: an outgoing one connects, and an accepted one comes up a
    /// moment after `authorize`. Sending before then fails with "not connected".
    pub async fn connected(&self) -> io::Result<()> {
        // Writable once connected; a failure is reported through SO_ERROR.
        match tokio::time::timeout(Duration::from_secs(10), self.0.writable()).await {
            Ok(guard) => drop(guard?),
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "voice link didn't come up")),
        }
        let mut err: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        cvt(unsafe {
            libc::getsockopt(self.0.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, &mut err as *mut _ as *mut libc::c_void, &mut len)
        })?;
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        Ok(())
    }

    pub fn set_voice(&self, voice: u16) -> io::Result<()> {
        setopt(self.0.get_ref(), SOL_BLUETOOTH, BT_VOICE, &voice)
    }

    /// Accept an incoming link held back by BT_DEFER_SETUP: reading from it lets it come up.
    pub fn authorize(&self) -> io::Result<()> {
        let mut b = [0u8; 1];
        let r = unsafe { libc::recv(self.0.as_raw_fd(), b.as_mut_ptr() as *mut libc::c_void, 1, libc::MSG_DONTWAIT) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::WouldBlock {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Largest packet the link takes.
    pub fn mtu(&self) -> Option<usize> {
        let mut opt: u16 = 0; // struct sco_options { __u16 mtu; }
        let mut len = size_of::<u16>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(self.0.as_raw_fd(), SOL_SCO, SCO_OPTIONS, &mut opt as *mut _ as *mut libc::c_void, &mut len)
        };
        (r == 0 && opt > 0).then_some(opt as usize)
    }

    /// One packet; 0 means the link closed.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0
            .async_io(Interest::READABLE, |fd| {
                let r = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
                if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as usize) }
            })
            .await
    }

    /// Send one packet without waiting. A full send queue drops it: voice can't wait.
    pub fn send(&self, buf: &[u8]) -> io::Result<()> {
        let r = unsafe {
            libc::send(self.0.as_raw_fd(), buf.as_ptr() as *const libc::c_void, buf.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
        };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::WouldBlock {
                return Err(e);
            }
        }
        Ok(())
    }
}
