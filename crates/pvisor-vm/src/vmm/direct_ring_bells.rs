//! One-shot host rendezvous for the two KVM ring doorbells.

use std::{
    fs::File,
    io::{self, IoSlice, IoSliceMut},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nix::{
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::socket::{
        getsockopt, recvmsg, sendmsg, sockopt, ControlMessage, ControlMessageOwned, MsgFlags,
    },
};

use crate::utils::eventfd::{EventFd, EFD_CLOEXEC, EFD_NONBLOCK};

const VERSION: u8 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct DirectRingBells {
    tx: EventFd,
    rx: EventFd,
    _offer: Option<Offer>,
}

struct Offer {
    stop: EventFd,
    worker: Option<JoinHandle<()>>,
    // Retain the binding after handing out the descriptors, so a second pair
    // cannot accidentally publish the same live ring generation.
    _listener: UnixListener,
}

impl Drop for Offer {
    fn drop(&mut self) {
        let _ = self.stop.write(1);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn same_owner(stream: &UnixStream) -> io::Result<()> {
    // SAFETY: geteuid has no arguments and no memory effects.
    if getsockopt(stream, sockopt::PeerCredentials)?.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn serve(acceptor: UnixListener, cancelled: EventFd, fds: [EventFd; 2]) {
    let mut issued = false;
    let mut poll_fds = [
        // SAFETY: the owned eventfd outlives the poll array.
        PollFd::new(
            unsafe { BorrowedFd::borrow_raw(cancelled.as_raw_fd()) },
            PollFlags::POLLIN,
        ),
        PollFd::new(acceptor.as_fd(), PollFlags::POLLIN),
    ];
    loop {
        match poll(&mut poll_fds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return,
        }
        if poll_fds[0]
            .revents()
            .is_some_and(|events| !events.is_empty())
        {
            return;
        }
        match acceptor.accept() {
            Ok((peer, _)) if !issued && same_owner(&peer).is_ok() => {
                let raw_fds = [fds[0].as_raw_fd(), fds[1].as_raw_fd()];
                issued = sendmsg::<()>(
                    peer.as_raw_fd(),
                    &[IoSlice::new(&[VERSION])],
                    &[ControlMessage::ScmRights(&raw_fds)],
                    MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT,
                    None,
                ) == Ok(1);
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return,
        }
    }
}

impl DirectRingBells {
    pub(crate) fn pair(ring: &File, listen: bool) -> io::Result<Self> {
        let metadata = ring.metadata()?;
        let name = format!("pvisor-ring-v1-{:x}-{:x}", metadata.dev(), metadata.ino());
        let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
        if listen {
            Self::offer(&addr)
        } else {
            Self::receive(&addr)
        }
    }

    fn offer(addr: &SocketAddr) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(addr)?;
        listener.set_nonblocking(true)?;
        let tx = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let rx = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let reversed_fds = [rx.try_clone()?, tx.try_clone()?];
        let acceptor = listener.try_clone()?;
        let stop = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let cancelled = stop.try_clone()?;
        let worker = thread::Builder::new()
            .name("ring-bell-pair".into())
            .spawn(move || serve(acceptor, cancelled, reversed_fds))?;
        Ok(Self {
            tx,
            rx,
            _offer: Some(Offer {
                stop,
                worker: Some(worker),
                _listener: listener,
            }),
        })
    }

    fn receive(addr: &SocketAddr) -> io::Result<Self> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let peer = loop {
            match UnixStream::connect_addr(addr) {
                Ok(peer) => break peer,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err),
            }
        };
        same_owner(&peer)?;
        peer.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        let mut payload = [0];
        let mut iov = [IoSliceMut::new(&mut payload)];
        // Linux SCM_MAX_FD. Allow reading and closing every delivered descriptor
        // even if the peer sends more than the two allowed by this protocol.
        let mut control = nix::cmsg_space!([libc::c_int; 253]);
        let received = recvmsg::<()>(
            peer.as_raw_fd(),
            &mut iov,
            Some(&mut control),
            MsgFlags::MSG_CMSG_CLOEXEC,
        )?;
        let mut fds = Vec::new();
        for item in received.cmsgs()? {
            if let ControlMessageOwned::ScmRights(rights) = item {
                // SAFETY: recvmsg installs each received fd into this process with ownership.
                fds.extend(
                    rights
                        .into_iter()
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                );
            }
        }
        let bytes = received.bytes;
        if bytes != 1 || payload != [VERSION] || fds.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ring doorbell offer",
            ));
        }
        use std::os::fd::IntoRawFd;
        let mut fds = fds.into_iter();
        // SAFETY: the received descriptors are newly owned; KVM validates eventfd type.
        let tx = unsafe { EventFd::from_raw_fd(fds.next().unwrap().into_raw_fd()) };
        let rx = unsafe { EventFd::from_raw_fd(fds.next().unwrap().into_raw_fd()) };
        Ok(Self {
            tx,
            rx,
            _offer: None,
        })
    }

    pub(crate) fn register(&self, vm: &kvm_ioctls::VmFd) -> Result<(), kvm_ioctls::Error> {
        // Outside the ring mapping and standard MMIO GSI allocation (5–15).
        const BELL_MMIO: u64 = 0x1_0040_0000;
        const BELL_IRQ: u32 = 16;
        vm.register_irqfd(&self.rx, BELL_IRQ)?;
        vm.register_ioevent(&self.tx, &kvm_ioctls::IoEventAddress::Mmio(BELL_MMIO), 1u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::memfd::{memfd_create, MFdFlags};

    fn ring() -> File {
        memfd_create(c"ring-bell-test", MFdFlags::MFD_CLOEXEC)
            .unwrap()
            .into()
    }

    #[test]
    fn one_offer_per_ring_and_each_direction_reaches_only_its_peer() {
        let first = ring();
        let second = ring();
        let server = DirectRingBells::pair(&first, true).unwrap();
        let other_server = DirectRingBells::pair(&second, true).unwrap();
        assert!(DirectRingBells::pair(&first, true).is_err());
        let client = DirectRingBells::pair(&first, false).unwrap();
        assert!(DirectRingBells::pair(&first, false).is_err());
        server.tx.write(3).unwrap();
        assert_eq!(client.rx.read().unwrap(), 3);
        assert_eq!(
            other_server.rx.read().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        client.tx.write(7).unwrap();
        assert_eq!(server.rx.read().unwrap(), 7);
        drop(server);
        drop(client);
        let replacement = ring();
        let replacement_server = DirectRingBells::pair(&replacement, true).unwrap();
        let replacement_client = DirectRingBells::pair(&replacement, false).unwrap();
        assert_eq!(
            replacement_server.rx.read().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            replacement_client.rx.read().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
