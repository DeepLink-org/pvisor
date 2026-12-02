use super::{
    defs::{self, uapi},
    proxy::{ProxyRemoval, RecvPkt},
};

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::socket::{
    accept, bind, connect, listen, recv, send, shutdown, socket, AddressFamily, Backlog, MsgFlags,
    Shutdown, SockFlag, SockType, UnixAddr,
};
use std::collections::{HashMap, VecDeque};
use std::num::Wrapping;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
use super::super::linux_errno::linux_errno_raw;
use super::super::Queue as VirtQueue;
use super::muxer::{push_packet, MuxerRx};
use super::muxer_rxq::MuxerRxQ;
use super::packet::{TsiAcceptReq, TsiConnectReq, TsiListenReq, TsiSendtoAddr, VsockPacket};
use super::proxy::{NewProxyType, Proxy, ProxyError, ProxyStatus, ProxyUpdate};
use crate::utils::epoll::EventSet;

use vm_memory::GuestMemoryMmap;

pub struct UnixProxy {
    id: u64,
    cid: u64,
    fd: Option<OwnedFd>,
    pub status: ProxyStatus,
    mem: GuestMemoryMmap,
    queue: Arc<Mutex<VirtQueue>>,
    rxq: Arc<Mutex<MuxerRxQ>>,
    path: PathBuf,
    peer_port: u32,
    local_port: u32,
    control_port: u32,
    peer_fwd_cnt: Wrapping<u32>,
    peer_buf_alloc: u32,
    tx_cnt: Wrapping<u32>,
    last_tx_cnt_sent: Wrapping<u32>,
    push_cnt: Wrapping<u32>,
    rx_cnt: Wrapping<u32>,
    pending_tx: VecDeque<u8>,
    finish_write: bool,
    peer_eof: bool,
    awaiting_direct_ack: bool,
    direct_control_only: bool,
}

const DIRECT_ACK: [u8; 1] = [1];

fn proxy_fd_create() -> Result<OwnedFd, ProxyError> {
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .map_err(ProxyError::CreatingSocket)?;

    configure_stream(&fd).map_err(ProxyError::CreatingSocket)?;
    Ok(fd)
}

fn configure_stream(fd: &impl AsFd) -> nix::Result<()> {
    let flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    #[cfg(target_os = "macos")]
    {
        let option_value: libc::c_int = 1;
        // SAFETY: the borrowed fd and c_int remain valid throughout this call.
        if unsafe {
            libc::setsockopt(
                fd.as_fd().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &option_value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&option_value) as libc::socklen_t,
            )
        } < 0
        {
            return Err(Errno::last());
        }
    }

    Ok(())
}

impl UnixProxy {
    pub fn new(
        id: u64,
        local_port: u32,
        control_port: u32,
        guest: super::proxy::ProxyGuest,
        path: PathBuf,
    ) -> Result<Self, ProxyError> {
        let super::proxy::ProxyGuest {
            cid,
            mem,
            queue,
            rxq,
        } = guest;
        let fd = proxy_fd_create()?;

        Ok(UnixProxy {
            id,
            cid,
            local_port,
            peer_port: 0,
            control_port,
            fd: Some(fd),
            status: ProxyStatus::Idle,
            mem,
            queue,
            rxq,
            peer_buf_alloc: 0,
            peer_fwd_cnt: Wrapping(0),
            path,
            tx_cnt: Wrapping(0),
            last_tx_cnt_sent: Wrapping(0),
            push_cnt: Wrapping(0),
            rx_cnt: Wrapping(0),
            pending_tx: VecDeque::new(),
            finish_write: false,
            peer_eof: false,
            awaiting_direct_ack: local_port == defs::DIRECT_INET_PORT,
            direct_control_only: local_port == defs::DIRECT_INET_PORT && direct_ring_configured(),
        })
    }

    pub fn new_reverse(
        id: u64,
        local_port: u32,
        peer_port: u32,
        fd: Option<OwnedFd>,
        guest: super::proxy::ProxyGuest,
    ) -> Self {
        let super::proxy::ProxyGuest {
            cid,
            mem,
            queue,
            rxq,
        } = guest;
        debug!("new_reverse: id={id} local_port={local_port} peer_port={peer_port}");
        UnixProxy {
            id,
            cid,
            local_port,
            peer_port,
            control_port: 0,
            status: if fd.is_some() {
                ProxyStatus::ReverseInit
            } else {
                ProxyStatus::Closed
            },
            fd,
            mem,
            queue,
            rxq,
            rx_cnt: Wrapping(0),
            tx_cnt: Wrapping(0),
            last_tx_cnt_sent: Wrapping(0),
            peer_buf_alloc: 0,
            peer_fwd_cnt: Wrapping(0),
            push_cnt: Wrapping(0),
            path: Default::default(),
            pending_tx: VecDeque::new(),
            finish_write: false,
            peer_eof: false,
            awaiting_direct_ack: false,
            direct_control_only: peer_port == defs::DIRECT_INET_PORT && direct_ring_configured(),
        }
    }

    fn io_interest(&self) -> EventSet {
        let mut events = EventSet::empty();
        if self.status == ProxyStatus::Connected && !self.peer_eof {
            events |= EventSet::IN;
        }
        if !self.pending_tx.is_empty() {
            events |= EventSet::OUT;
        }
        events
    }

    fn try_write(&mut self, bytes: &[u8]) -> nix::Result<()> {
        // Queued bytes still occupy advertised credit until written to the host socket.
        if bytes.len() > defs::CONN_TX_BUF_SIZE - self.pending_tx.len() || self.finish_write {
            return Err(Errno::ENOBUFS);
        }
        let sent = if self.pending_tx.is_empty() {
            send_nonblocking(self.as_raw_fd(), bytes)?
        } else {
            0
        };
        self.tx_cnt += Wrapping(sent as u32);
        self.pending_tx.extend(bytes[sent..].iter().copied());
        Ok(())
    }

    fn flush_pending(&mut self) -> nix::Result<()> {
        let sent = send_nonblocking(self.as_raw_fd(), self.pending_tx.as_slices().0)?;
        self.tx_cnt += Wrapping(sent as u32);
        self.pending_tx.drain(..sent);
        if self.pending_tx.is_empty() {
            self.pending_tx = VecDeque::new();
            if self.finish_write {
                shutdown(self.as_raw_fd(), Shutdown::Write)?;
            }
        }
        Ok(())
    }

    fn publish_tx_credit(&mut self, update: &mut ProxyUpdate) {
        let unreported = (self.tx_cnt - self.last_tx_cnt_sent).0;
        // Linux peers may stop sending well before the host's advertised window.
        let threshold = (self.peer_buf_alloc / 2).clamp(1, (defs::CONN_TX_BUF_SIZE / 4) as u32);
        if unreported >= threshold {
            self.last_tx_cnt_sent = self.tx_cnt;
            let rx = MuxerRx::CreditUpdate {
                local_port: self.local_port,
                peer_port: self.peer_port,
                fwd_cnt: self.tx_cnt.0,
            };
            push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
            update.signal_queue = true;
        }
    }

    fn reset_connection(&mut self) -> ProxyUpdate {
        self.push_reset();
        let mut update = self.release();
        update.signal_queue = true;
        update
    }

    fn push_op_response(&self) {
        let rx = MuxerRx::OpResponse {
            local_port: self.local_port,
            peer_port: self.peer_port,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn push_connect_rsp(&self, result: i32) {
        debug!(
            "push_connect_rsp: id: {}, control_port: {}, result: {}",
            self.id, self.control_port, result
        );

        // This response goes to the control port (DGRAM).
        let rx = MuxerRx::ConnResponse {
            local_port: 1025,
            peer_port: self.control_port,
            result,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn push_reset(&self) {
        debug!(
            "push_reset: id: {}, peer_port: {}, local_port: {}",
            self.id, self.peer_port, self.local_port
        );

        let rx = MuxerRx::Reset {
            local_port: self.local_port,
            peer_port: self.peer_port,
        };

        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn peer_avail_credit(&self) -> usize {
        self.peer_buf_alloc
            .saturating_sub((self.rx_cnt - self.peer_fwd_cnt).0) as usize
    }

    fn recv_to_pkt(&self, pkt: &mut VsockPacket) -> RecvPkt {
        if let Some(buf) = pkt.buf_mut() {
            let peer_credit = self.peer_avail_credit();
            let max_len = std::cmp::min(buf.len(), peer_credit);

            debug!(
                "recv_to_pkt: peer_avail_credit={}, buf.len={}, max_len={}",
                self.peer_avail_credit(),
                buf.len(),
                max_len
            );

            if max_len == 0 {
                return RecvPkt::WaitForCredit;
            }

            match recv(
                self.as_raw_fd(),
                &mut buf[..max_len],
                MsgFlags::MSG_DONTWAIT,
            ) {
                Ok(cnt) => {
                    debug!("recv cnt={cnt}");
                    if cnt > 0 {
                        debug!("recv rx_cnt={}", self.rx_cnt);
                        RecvPkt::Read(cnt)
                    } else {
                        RecvPkt::Close
                    }
                }
                Err(e) => {
                    debug!("recv_pkt: recv error: {e:?}");
                    RecvPkt::Error
                }
            }
        } else {
            debug!("recv_pkt: pkt without buf");
            RecvPkt::Error
        }
    }

    fn recv_pkt(&mut self) -> (bool, bool) {
        let mut have_used = false;
        let mut wait_credit = false;
        let mut queue = self.queue.lock().unwrap();

        while let Some(head) = queue.pop(&self.mem) {
            let len = match VsockPacket::from_rx_virtq_head(&head) {
                Ok(mut pkt) => match self.recv_to_pkt(&mut pkt) {
                    RecvPkt::WaitForCredit => {
                        wait_credit = true;
                        0
                    }
                    RecvPkt::Read(cnt) => {
                        self.rx_cnt += Wrapping(cnt as u32);
                        self.init_data_pkt(&mut pkt);
                        pkt.set_len(cnt as u32);
                        pkt.hdr().len() + cnt
                    }
                    RecvPkt::Close => {
                        self.peer_eof = true;
                        0
                    }
                    RecvPkt::Error => 0,
                },
                Err(e) => {
                    debug!("recv_pkt: RX queue error: {e:?}");
                    0
                }
            };

            if len == 0 {
                queue.undo_pop();
                break;
            } else {
                have_used = true;
                self.push_cnt += Wrapping(len as u32);
                debug!(
                    "recv_pkt: pushing packet with {} bytes, push_cnt={}",
                    len, self.push_cnt
                );
                if let Err(e) = queue.add_used(&self.mem, head.index, len as u32) {
                    error!("failed to add used elements to the queue: {e:?}");
                }
            }
        }

        debug!("recv_pkt: have_used={have_used}");
        (have_used, wait_credit)
    }

    fn init_data_pkt(&self, pkt: &mut VsockPacket) {
        debug!(
            "init_data_pkt: id={}, local_port={}, peer_port={}",
            self.id, self.local_port, self.peer_port
        );

        pkt.set_op(uapi::VSOCK_OP_RW)
            .set_src_cid(uapi::VSOCK_HOST_CID)
            .set_dst_cid(self.cid)
            .set_src_port(self.local_port)
            .set_dst_port(self.peer_port)
            .set_type(uapi::VSOCK_TYPE_STREAM)
            .set_flags(0)
            .set_buf_alloc(defs::CONN_TX_BUF_SIZE as u32)
            .set_fwd_cnt(self.tx_cnt.0);
    }
}

fn direct_ring_configured() -> bool {
    std::env::var_os("PVISOR_DIAG_NATIVE_DIRECT_RING").is_some()
        && std::env::var_os("PVISOR_DIAG_NATIVE_DIRECT_INET").is_some()
}

fn send_nonblocking(fd: RawFd, bytes: &[u8]) -> nix::Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    #[cfg(target_os = "macos")]
    let flags = MsgFlags::empty();
    #[cfg(target_os = "linux")]
    let flags = MsgFlags::MSG_NOSIGNAL;
    match send(fd, bytes, flags) {
        Err(Errno::EAGAIN | Errno::EINTR) => Ok(0),
        result => result,
    }
}

impl Proxy for UnixProxy {
    fn closed_reverse_unix(&self) -> bool {
        self.status == ProxyStatus::Closed
            && self.fd.is_none()
            && self.path.as_os_str().is_empty()
            && self.id == (u64::from(self.peer_port) << 32 | u64::from(self.local_port))
    }

    fn id(&self) -> u64 {
        self.id
    }

    fn status(&self) -> ProxyStatus {
        self.status
    }

    fn connect(&mut self, _pkt: &VsockPacket, _req: TsiConnectReq) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        let addr = UnixAddr::new(&self.path).unwrap();

        let result = match connect(self.as_raw_fd(), &addr) {
            Ok(()) => {
                debug!("connect: Connected");
                self.status = ProxyStatus::Connected;
                0
            }
            Err(nix::errno::Errno::EINPROGRESS) => {
                debug!("connect: Connecting");
                self.status = ProxyStatus::Connecting;
                0
            }
            Err(e) => {
                debug!("Error connecting: {e}");
                #[cfg(target_os = "macos")]
                let errno = -linux_errno_raw(Errno::last_raw());
                #[cfg(target_os = "linux")]
                let errno = -Errno::last_raw();
                errno
            }
        };

        if self.status == ProxyStatus::Connecting {
            update.polling = Some((self.id, self.as_raw_fd(), EventSet::IN | EventSet::OUT));
        } else {
            if self.status == ProxyStatus::Connected {
                update.polling = Some((self.id, self.as_raw_fd(), EventSet::IN));
            }
            if !self.awaiting_direct_ack {
                self.push_connect_rsp(result);
            }
        }

        update
    }

    fn confirm_connect(&mut self, pkt: &VsockPacket) -> Option<ProxyUpdate> {
        self.fd.as_ref()?;
        debug!(
            "confirm_connect: local_port={} peer_port={}, src_port={}, dst_port={}",
            pkt.dst_port(),
            pkt.src_port(),
            self.local_port,
            self.peer_port,
        );

        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());

        self.local_port = pkt.dst_port();
        self.peer_port = pkt.src_port();

        if self.awaiting_direct_ack {
            return (self.status == ProxyStatus::Idle).then(|| self.reset_connection());
        }
        self.push_op_response();

        None
    }

    fn getpeername(&mut self, _pkt: &VsockPacket) {
        todo!();
    }

    fn sendmsg(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        if self.fd.is_none()
            || self.awaiting_direct_ack
            || !matches!(
                self.status,
                ProxyStatus::Connected | ProxyStatus::WaitingCreditUpdate
            )
        {
            return ProxyUpdate::default();
        }
        // The peer can acknowledge received bytes on data packets as well.
        let previous_interest = self.io_interest();
        let mut update = self.update_peer_credit(pkt);
        let len = pkt.len() as usize;
        if self.direct_control_only && len != 0 {
            return self.reset_connection();
        }
        if len != 0 {
            let Some(bytes) = pkt.buf().and_then(|buf| buf.get(..len)) else {
                return self.reset_connection();
            };
            if self.try_write(bytes).is_err() {
                return self.reset_connection();
            }
        }
        let interest = self.io_interest();
        if previous_interest != interest {
            update.polling = Some((self.id, self.as_raw_fd(), interest));
        }
        self.publish_tx_credit(&mut update);
        update
    }

    fn sendto_addr(&mut self, _req: TsiSendtoAddr) -> ProxyUpdate {
        todo!();
    }

    fn listen(
        &mut self,
        _pkt: &VsockPacket,
        _req: TsiListenReq,
        _host_port_map: &Option<HashMap<u16, u16>>,
    ) -> ProxyUpdate {
        todo!();
    }

    fn accept(&mut self, _req: TsiAcceptReq) -> ProxyUpdate {
        todo!();
    }

    fn update_peer_credit(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        if self.fd.is_none() {
            return ProxyUpdate::default();
        }
        debug!(
            "update_credit: buf_alloc={} rx_cnt={} fwd_cnt={}",
            pkt.buf_alloc(),
            self.rx_cnt,
            pkt.fwd_cnt()
        );
        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());

        if self.status != ProxyStatus::WaitingCreditUpdate || self.peer_avail_credit() == 0 {
            return ProxyUpdate::default();
        }
        self.status = ProxyStatus::Connected;

        ProxyUpdate {
            polling: Some((self.id, self.as_raw_fd(), self.io_interest())),
            ..Default::default()
        }
    }

    fn push_op_request(&self) {
        debug!(
            "push_op_request: id={}, local_port={} peer_port={}",
            self.id, self.local_port, self.peer_port
        );

        // This packet goes to the connection.
        let rx = MuxerRx::OpRequest {
            local_port: self.local_port,
            peer_port: self.peer_port,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn process_op_response(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        if self.fd.is_none() {
            return ProxyUpdate::default();
        }
        debug!(
            "process_op_response: id={} src_port={} dst_port={}",
            self.id,
            pkt.src_port(),
            pkt.dst_port()
        );

        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());

        if self.peer_port == defs::DIRECT_INET_PORT
            && send_nonblocking(self.as_raw_fd(), &DIRECT_ACK) != Ok(DIRECT_ACK.len())
        {
            return self.reset_connection();
        }
        self.status = ProxyStatus::Connected;

        ProxyUpdate {
            polling: Some((self.id, self.as_raw_fd(), EventSet::IN)),
            ..Default::default()
        }
    }

    fn enqueue_accept(&mut self) {
        todo!();
    }

    fn shutdown(&mut self, pkt: &VsockPacket) {
        if self.fd.is_none() {
            return;
        }
        let recv_off = pkt.flags() & uapi::VSOCK_FLAGS_SHUTDOWN_RCV != 0;
        let send_off = pkt.flags() & uapi::VSOCK_FLAGS_SHUTDOWN_SEND != 0;

        if recv_off {
            if let Err(e) = shutdown(self.as_raw_fd(), Shutdown::Read) {
                warn!("error shutting down socket read: {e}");
            }
        }
        if send_off && !self.finish_write {
            self.finish_write = true;
            if self.pending_tx.is_empty() {
                if let Err(e) = shutdown(self.as_raw_fd(), Shutdown::Write) {
                    warn!("error shutting down socket write: {e}");
                }
            }
        }
    }

    fn release(&mut self) -> ProxyUpdate {
        debug!(
            "release: id={}, tx_cnt={}, last_tx_cnt={}",
            self.id, self.tx_cnt, self.last_tx_cnt_sent
        );

        // A connection that never reached Connected carries no data and is not
        // registered for polling yet, so there is nothing to reserve its id for.
        // Keeping it would leave the accepted host socket open, and its peer
        // blocked, until the reaper reclaims the proxy.
        let remove_proxy = match self.status {
            ProxyStatus::ReverseInit | ProxyStatus::Connecting => ProxyRemoval::Immediate,
            _ => ProxyRemoval::Deferred,
        };

        self.status = ProxyStatus::Closed;
        self.pending_tx = VecDeque::new();
        let mut update = ProxyUpdate {
            remove_proxy,
            ..Default::default()
        };
        update.retire_socket(self.id, &mut self.fd);
        update
    }

    fn process_event(&mut self, evset: EventSet) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();
        if self.fd.is_none() {
            return update;
        }
        let previous_interest = self.io_interest();

        if evset.contains(EventSet::HANG_UP) {
            debug!("process_event: HANG_UP");

            if self.status == ProxyStatus::Connecting && !self.awaiting_direct_ack {
                self.push_connect_rsp(-libc::ECONNREFUSED);
            } else {
                self.push_reset();
            }

            self.status = ProxyStatus::Closed;
            self.pending_tx = VecDeque::new();
            update.polling = Some((self.id, self.as_raw_fd(), EventSet::empty()));
            update.signal_queue = true;
            update.remove_proxy = ProxyRemoval::Deferred;
            update.retire_socket(self.id, &mut self.fd);

            return update;
        }

        if evset.contains(EventSet::IN) {
            debug!("process_event: IN");
            if self.awaiting_direct_ack && self.status == ProxyStatus::Connected {
                let mut ack = [0];
                return match recv(self.as_raw_fd(), &mut ack, MsgFlags::MSG_DONTWAIT) {
                    Ok(1) if ack == DIRECT_ACK => {
                        self.awaiting_direct_ack = false;
                        self.push_op_response();
                        update.signal_queue = true;
                        update
                    }
                    Err(Errno::EAGAIN | Errno::EINTR) => update,
                    _ => self.reset_connection(),
                };
            }
            if self.status == ProxyStatus::Connected && !self.peer_eof {
                let (signal_queue, wait_credit) = self.recv_pkt();
                update.signal_queue = signal_queue;

                if self.peer_eof {
                    let rx = MuxerRx::ShutdownWrite {
                        local_port: self.local_port,
                        peer_port: self.peer_port,
                        fwd_cnt: self.tx_cnt.0,
                    };
                    push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
                    update.signal_queue = true;
                }
                if wait_credit && self.status != ProxyStatus::WaitingCreditUpdate {
                    self.status = ProxyStatus::WaitingCreditUpdate;
                    let rx = MuxerRx::CreditRequest {
                        local_port: self.local_port,
                        peer_port: self.peer_port,
                        fwd_cnt: self.tx_cnt.0,
                    };
                    update.push_credit_req = Some(rx);
                }
            } else {
                debug!("EventSet::IN while not connected: {:?}", self.status);
            }
        }

        if evset.contains(EventSet::OUT) {
            debug!("process_event: OUT");
            if self.status == ProxyStatus::Connecting {
                if self.awaiting_direct_ack
                    && nix::sys::socket::getsockopt(
                        self.fd.as_ref().unwrap(),
                        nix::sys::socket::sockopt::SocketError,
                    ) != Ok(0)
                {
                    return self.reset_connection();
                }
                self.status = ProxyStatus::Connected;
                if !self.awaiting_direct_ack {
                    self.push_connect_rsp(0);
                    update.signal_queue = true;
                }
                update.polling = Some((self.id, self.as_raw_fd(), self.io_interest()));
            } else if !self.pending_tx.is_empty() {
                if self.flush_pending().is_err() {
                    return self.reset_connection();
                }
                self.publish_tx_credit(&mut update);
            }
        }

        let interest = self.io_interest();
        if previous_interest != interest {
            update.polling = Some((self.id, self.as_raw_fd(), interest));
        }
        update
    }
}

impl AsRawFd for UnixProxy {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

pub struct UnixAcceptorProxy {
    path: PathBuf,
    id: u64,
    fd: OwnedFd,
    peer_port: u32,
}

impl UnixAcceptorProxy {
    pub fn new(id: u64, path: &PathBuf, peer_port: u32) -> Result<Self, ProxyError> {
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .map_err(ProxyError::CreatingSocket)?;
        bind(
            fd.as_raw_fd(),
            &UnixAddr::new(path).map_err(ProxyError::CreatingSocket)?,
        )
        .map_err(ProxyError::CreatingSocket)?;
        listen(&fd, Backlog::new(5).map_err(ProxyError::CreatingSocket)?)
            .map_err(ProxyError::CreatingSocket)?;
        Ok(UnixAcceptorProxy {
            path: path.clone(),
            id,
            fd,
            peer_port,
        })
    }
}

impl Proxy for UnixAcceptorProxy {
    fn snapshot_listener(&self) -> Option<(u32, &std::path::Path)> {
        Some((self.peer_port, &self.path))
    }
    fn id(&self) -> u64 {
        self.id
    }
    fn status(&self) -> ProxyStatus {
        ProxyStatus::WaitingOnAccept
    }
    fn connect(&mut self, _: &VsockPacket, _: TsiConnectReq) -> ProxyUpdate {
        unreachable!()
    }
    fn getpeername(&mut self, _: &VsockPacket) {
        unreachable!()
    }
    fn sendmsg(&mut self, _: &VsockPacket) -> ProxyUpdate {
        unreachable!()
    }
    fn sendto_addr(&mut self, _: TsiSendtoAddr) -> ProxyUpdate {
        unreachable!()
    }
    fn listen(
        &mut self,
        _: &VsockPacket,
        _: TsiListenReq,
        _: &Option<HashMap<u16, u16>>,
    ) -> ProxyUpdate {
        unreachable!()
    }
    fn accept(&mut self, _: TsiAcceptReq) -> ProxyUpdate {
        unreachable!()
    }
    fn update_peer_credit(&mut self, _: &VsockPacket) -> ProxyUpdate {
        unreachable!()
    }
    fn process_op_response(&mut self, _: &VsockPacket) -> ProxyUpdate {
        unreachable!()
    }
    fn release(&mut self) -> ProxyUpdate {
        unreachable!()
    }
    fn process_event(&mut self, evset: EventSet) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        if evset.contains(EventSet::HANG_UP) {
            debug!("process_event: HANG_UP");
            update.polling = Some((self.id, self.fd.as_raw_fd(), EventSet::empty()));
            update.signal_queue = true;
            update.remove_proxy = ProxyRemoval::Deferred;
            return update;
        }
        if evset.contains(EventSet::IN) {
            match accept(self.fd.as_raw_fd()) {
                Ok(accept_fd) => {
                    // Safe because we've just obtained the FD from the `accept` call above.
                    let new_fd = unsafe { OwnedFd::from_raw_fd(accept_fd) };
                    if let Err(e) = configure_stream(&new_fd) {
                        warn!(
                            "error configuring accepted Unix stream: id={}, err={e}",
                            self.id
                        );
                        return update;
                    }
                    update.new_proxy = Some((
                        self.peer_port,
                        new_fd,
                        AddressFamily::Unix,
                        NewProxyType::Unix,
                    ));
                }
                Err(e) => warn!("error accepting connection: id={}, err={}", self.id, e),
            };
            update.signal_queue = true;
        }
        update
    }
}

impl AsRawFd for UnixAcceptorProxy {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use vm_memory::GuestAddress;

    fn connected_proxy(host: UnixStream) -> UnixProxy {
        configure_stream(&host).unwrap();
        let guest = super::super::proxy::ProxyGuest {
            cid: 3,
            mem: GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap(),
            queue: Arc::new(Mutex::new(VirtQueue::new(256))),
            rxq: Arc::new(Mutex::new(MuxerRxQ::new())),
        };
        let mut proxy = UnixProxy::new_reverse(1, 1026, 1025, Some(host.into()), guest);
        proxy.status = ProxyStatus::Connected;
        proxy
    }

    #[test]
    fn returns_credit_before_small_window_guest_stalls() {
        let (host, _peer) = UnixStream::pair().unwrap();
        let mut proxy = connected_proxy(host);
        proxy.peer_buf_alloc = 256 * 1024;
        proxy.tx_cnt = Wrapping(128 * 1024 - 1);
        let mut update = ProxyUpdate::default();
        proxy.publish_tx_credit(&mut update);
        assert!(!update.signal_queue);

        proxy.tx_cnt += Wrapping(1);
        proxy.publish_tx_credit(&mut update);
        assert!(update.signal_queue);
        assert_eq!(proxy.last_tx_cnt_sent.0, 128 * 1024);
        assert!(!proxy.rxq.lock().unwrap().is_empty());
    }

    #[test]
    fn backpressured_writer_preserves_order_without_blocking_another_proxy() {
        let (host, mut slow_peer) = UnixStream::pair().unwrap();
        nix::sys::socket::setsockopt(&host, nix::sys::socket::sockopt::SndBuf, &4096).unwrap();
        slow_peer.set_nonblocking(true).unwrap();
        let mut slow = connected_proxy(host);
        let bytes: Vec<u8> = (0..131_072).map(|i| (i % 251) as u8).collect();
        slow.try_write(&bytes[..65_536]).unwrap();
        assert!(slow.tx_cnt.0 > 0, "fixture did not exercise a short write");
        assert!(!slow.pending_tx.is_empty());
        slow.try_write(&bytes[65_536..]).unwrap();
        assert_eq!(slow.pending_tx.len() + slow.tx_cnt.0 as usize, bytes.len());
        assert!(slow.io_interest().contains(EventSet::OUT));

        let over_credit = vec![0; defs::CONN_TX_BUF_SIZE - slow.pending_tx.len() + 1];
        assert_eq!(slow.try_write(&over_credit), Err(Errno::ENOBUFS));

        let (host, mut ready_peer) = UnixStream::pair().unwrap();
        ready_peer
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let mut ready = connected_proxy(host);
        ready.try_write(b"ready").unwrap();
        let mut message = [0; 5];
        ready_peer.read_exact(&mut message).unwrap();
        assert_eq!(&message, b"ready");

        slow.finish_write = true;
        let mut read = Vec::new();
        for _ in 0..128 {
            match slow_peer.read_to_end(&mut read) {
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(!slow.pending_tx.is_empty(), "EOF did not follow the queue");
                    slow.process_event(EventSet::OUT);
                }
                Err(err) => panic!("read pending bytes: {err}"),
            }
        }
        assert_eq!(read, bytes);
        assert_eq!(slow_peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(slow.tx_cnt.0 as usize, read.len());
        assert!(slow.pending_tx.is_empty());
        assert!(!slow.io_interest().contains(EventSet::OUT));
    }

    #[rstest::rstest]
    #[case::duplicate_ack(10, 0, false)]
    #[case::smaller_window(9, 0, false)]
    #[case::advanced_ack(10, 1, true)]
    fn stalled_proxy_resumes_only_with_credit(
        #[case] window: u32,
        #[case] acknowledged: u32,
        #[case] resumes: bool,
    ) {
        use crate::devices::virtio::{queue, Descriptor, DescriptorChain};
        use vm_memory::Bytes;

        let (host, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 8192)]).unwrap();
        mem.write_obj(
            Descriptor {
                addr: 4096,
                len: 64,
                flags: queue::VIRTQ_DESC_F_WRITE,
                next: 0,
            },
            GuestAddress(0),
        )
        .unwrap();
        let chain = DescriptorChain::checked_new(&mem, GuestAddress(0), 1, 0).unwrap();
        let mut header = VsockPacket::from_rx_virtq_head(&chain).unwrap();
        header.set_buf_alloc(window).set_fwd_cnt(acknowledged);
        let guest = super::super::proxy::ProxyGuest {
            cid: 3,
            mem: mem.clone(),
            queue: Arc::new(Mutex::new(VirtQueue::new(256))),
            rxq: Arc::new(Mutex::new(MuxerRxQ::new())),
        };
        let mut proxy = UnixProxy::new_reverse(1, 1026, 1025, Some(host.into()), guest);
        proxy.rx_cnt = Wrapping(10);
        proxy.status = ProxyStatus::WaitingCreditUpdate;
        assert_eq!(proxy.update_peer_credit(&header).polling.is_some(), resumes);
        assert_eq!(proxy.status == ProxyStatus::Connected, resumes);
    }

    #[test]
    fn released_connection_keeps_tombstone_without_holding_host_socket() {
        let (host, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        let guest = super::super::proxy::ProxyGuest {
            cid: 3,
            mem: GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap(),
            queue: Arc::new(Mutex::new(VirtQueue::new(256))),
            rxq: Arc::new(Mutex::new(MuxerRxQ::new())),
        };
        let mut proxy = UnixProxy::new_reverse(1, 1026, 1025, Some(host.into()), guest);
        proxy.status = ProxyStatus::Connected;
        let update = proxy.release();
        assert!(matches!(update.remove_proxy, ProxyRemoval::Deferred));
        drop(update);
        assert_eq!(
            peer.read(&mut [0u8; 1]).unwrap(),
            0,
            "terminal proxy retains a live socket"
        );
        assert_eq!(proxy.status, ProxyStatus::Closed);
        // Keep the proxy alive: protocol id retention must not retain its fd.
        assert_eq!(proxy.as_raw_fd(), -1);
    }
}
