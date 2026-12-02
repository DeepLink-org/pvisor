use crate::utils::eventfd::{EventFd, EFD_NONBLOCK};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use super::super::Queue as VirtQueue;
use super::defs;
use super::defs::uapi;
use super::muxer_rxq::{rx_to_pkt, MuxerRxQ};
use super::muxer_thread::MuxerThread;
use super::packet::{TsiConnectReq, TsiGetnameRsp, VsockPacket};
use super::proxy::{Proxy, ProxyRemoval, ProxyUpdate};
use super::reaper::ReaperThread;
#[cfg(target_os = "macos")]
use super::timesync::TimesyncThread;
use super::tsi_dgram::TsiDgramProxy;
use super::tsi_stream::TsiStreamProxy;
use super::unix::UnixProxy;
use super::TsiFlags;
use super::VsockError;
use crate::utils::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use crossbeam_channel::{unbounded, Sender};
use vm_memory::GuestMemoryMmap;

use crate::devices::virtio::InterruptTransport;
use std::net::{Ipv4Addr, SocketAddrV4};

pub type ProxyMap = Arc<RwLock<HashMap<u64, Mutex<Box<dyn Proxy>>>>>;

/// A muxer RX queue item.
#[derive(Debug)]
pub enum MuxerRx {
    Reset {
        local_port: u32,
        peer_port: u32,
    },
    ShutdownWrite {
        local_port: u32,
        peer_port: u32,
        fwd_cnt: u32,
    },
    GetnameResponse {
        local_port: u32,
        peer_port: u32,
        data: TsiGetnameRsp,
    },
    ConnResponse {
        local_port: u32,
        peer_port: u32,
        result: i32,
    },
    OpRequest {
        local_port: u32,
        peer_port: u32,
    },
    OpResponse {
        local_port: u32,
        peer_port: u32,
    },
    CreditRequest {
        local_port: u32,
        peer_port: u32,
        fwd_cnt: u32,
    },
    CreditUpdate {
        local_port: u32,
        peer_port: u32,
        fwd_cnt: u32,
    },
    ListenResponse {
        local_port: u32,
        peer_port: u32,
        result: i32,
    },
    AcceptResponse {
        local_port: u32,
        peer_port: u32,
        result: i32,
    },
}

pub fn push_packet(
    cid: u64,
    rx: MuxerRx,
    rxq_mutex: &Arc<Mutex<MuxerRxQ>>,
    queue_mutex: &Arc<Mutex<VirtQueue>>,
    mem: &GuestMemoryMmap,
) {
    let mut queue = queue_mutex.lock().unwrap();
    if let Some(head) = queue.pop(mem) {
        if let Ok(mut pkt) = VsockPacket::from_rx_virtq_head(&head) {
            rx_to_pkt(cid, rx, &mut pkt);
            if let Err(e) = queue.add_used(mem, head.index, pkt.hdr().len() as u32 + pkt.len()) {
                error!("failed to add used elements to the queue: {e:?}");
            }
        }
    } else {
        debug!("guest RX queue has no descriptors; deferring packet to rxq");
        drop(queue);
        rxq_mutex.lock().unwrap().push(rx);
    }
}

/// External connections are excluded. Only validated idle configured listeners
/// may be reconstructed from their port/path mapping; active proxies reject capture.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VsockSnapshot {
    cid: u64,
    host_port_map: Option<HashMap<u16, u16>>,
    unix_ipc_port_map: Option<HashMap<u32, (PathBuf, bool)>>,
    tsi_flags: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    // Connection ID and remaining quarantine time, independent of host clocks.
    closed_reverse_ports: Vec<(u64, std::time::Duration)>,
}

impl VsockSnapshot {
    pub(crate) fn rebind_listener(
        &mut self,
        port: u32,
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> Result<bool, String> {
        if self.tsi_flags != 0 || self.host_port_map.as_ref().is_some_and(|p| !p.is_empty()) {
            return Err("branch listener requires plain AF_VSOCK without TSI".into());
        }
        let Some(mapping) = self
            .unix_ipc_port_map
            .as_mut()
            .and_then(|p| p.get_mut(&port))
        else {
            return Ok(false);
        };
        if mapping.0 != source || !mapping.1 {
            return Err("branch listener source mismatch".into());
        }
        mapping.0 = destination.to_owned();
        Ok(true)
    }
}

pub struct VsockMuxer {
    worker_fault: Option<&'static str>,
    stop: Arc<AtomicBool>,
    stopfd: Arc<EventFd>,
    worker: Option<JoinHandle<MuxerThread>>,
    parked_worker: Option<MuxerThread>,
    reaper: Option<JoinHandle<ReaperThread>>,
    parked_reaper: Option<ReaperThread>,
    #[cfg(target_os = "macos")]
    timesync: Option<JoinHandle<TimesyncThread>>,
    #[cfg(target_os = "macos")]
    parked_timesync: Option<TimesyncThread>,
    cid: u64,
    host_port_map: Option<HashMap<u16, u16>>,
    queue: Option<Arc<Mutex<VirtQueue>>>,
    mem: Option<GuestMemoryMmap>,
    rxq: Arc<Mutex<MuxerRxQ>>,
    epoll: Epoll,
    interrupt: Option<InterruptTransport>,
    proxy_map: ProxyMap,
    reaper_sender: Option<Sender<u64>>,
    restored_ports: Vec<(u64, std::time::Duration)>,
    unix_ipc_port_map: Option<HashMap<u32, (PathBuf, bool)>>,
    tsi_flags: TsiFlags,
}

impl VsockMuxer {
    pub(crate) fn new(
        cid: u64,
        host_port_map: Option<HashMap<u16, u16>>,
        unix_ipc_port_map: Option<HashMap<u32, (PathBuf, bool)>>,
        tsi_flags: TsiFlags,
    ) -> Self {
        let stopfd = Arc::new(EventFd::new(EFD_NONBLOCK).unwrap());
        let epoll = Epoll::new().unwrap();
        epoll
            .ctl(
                ControlOperation::Add,
                stopfd.as_raw_fd(),
                &EpollEvent::new(EventSet::IN, u64::MAX),
            )
            .unwrap();
        VsockMuxer {
            worker_fault: None,
            stop: Arc::new(AtomicBool::new(false)),
            stopfd,
            worker: None,
            parked_worker: None,
            reaper: None,
            parked_reaper: None,
            #[cfg(target_os = "macos")]
            timesync: None,
            #[cfg(target_os = "macos")]
            parked_timesync: None,
            cid,
            host_port_map,
            queue: None,
            mem: None,
            rxq: Arc::new(Mutex::new(MuxerRxQ::new())),
            epoll,
            interrupt: None,
            proxy_map: Arc::new(RwLock::new(HashMap::new())),
            reaper_sender: None,
            restored_ports: Vec::new(),
            unix_ipc_port_map,
            tsi_flags,
        }
    }

    pub(crate) fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        queue: Arc<Mutex<VirtQueue>>,
        interrupt: InterruptTransport,
        frozen: bool,
    ) {
        self.queue = Some(queue.clone());
        self.mem = Some(mem.clone());
        self.interrupt = Some(interrupt.clone());

        #[cfg(target_os = "macos")]
        {
            let timesync = TimesyncThread::new(
                self.stop.clone(),
                self.cid,
                mem.clone(),
                queue.clone(),
                interrupt.clone(),
            );
            self.parked_timesync = Some(timesync);
        }

        let (sender, receiver) = unbounded();

        let mut reaper = ReaperThread::new(receiver, self.proxy_map.clone(), self.stop.clone());
        for (id, remaining) in self.restored_ports.drain(..) {
            let proxy = UnixProxy::new_reverse(
                id,
                id as u32,
                (id >> 32) as u32,
                None,
                super::proxy::ProxyGuest {
                    cid: self.cid,
                    mem: mem.clone(),
                    queue: queue.clone(),
                    rxq: self.rxq.clone(),
                },
            );
            self.proxy_map
                .write()
                .unwrap()
                .insert(id, Mutex::new(Box::new(proxy)));
            reaper.reserve(id, remaining);
        }
        let thread = MuxerThread::new(super::muxer_thread::MuxerThreadConfig {
            stop: self.stop.clone(),
            stopfd: self.stopfd.clone(),
            cid: self.cid,
            epoll: self.epoll.clone(),
            rxq: self.rxq.clone(),
            proxy_map: self.proxy_map.clone(),
            mem,
            queue,
            interrupt: interrupt.clone(),
            reaper_sender: sender.clone(),
            unix_ipc_port_map: self.unix_ipc_port_map.clone().unwrap_or_default(),
        });
        self.parked_worker = Some(thread);
        self.reaper_sender = Some(sender);
        self.parked_reaper = Some(reaper);
        if frozen {
            self.stop.store(true, Ordering::Release);
        } else {
            self.thaw().expect("fresh vsock workers");
        }
    }

    fn request_stop(&self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        self.stopfd.write(1).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        if let Some(thread) = &self.timesync {
            thread.thread().unpark();
        }
        Ok(())
    }

    pub fn freeze(&mut self) -> Result<bool, String> {
        if let Some(fault) = self.worker_fault {
            return Err(fault.into());
        }
        if !self.stop.load(Ordering::Acquire) {
            self.request_stop()?;
        }
        if self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            self.parked_worker = match self.worker.take().unwrap().join() {
                Ok(worker) => Some(worker),
                Err(_) => {
                    self.worker_fault = Some("vsock muxer panicked");
                    return Err("vsock muxer panicked".into());
                }
            };
        }
        if self.reaper.as_ref().is_some_and(|w| w.is_finished()) {
            self.parked_reaper = match self.reaper.take().unwrap().join() {
                Ok(worker) => Some(worker),
                Err(_) => {
                    self.worker_fault = Some("vsock reaper panicked");
                    return Err("vsock reaper panicked".into());
                }
            };
        }
        #[cfg(target_os = "macos")]
        if self.timesync.as_ref().is_some_and(|w| w.is_finished()) {
            self.parked_timesync = match self.timesync.take().unwrap().join() {
                Ok(worker) => Some(worker),
                Err(_) => {
                    self.worker_fault = Some("vsock timesync panicked");
                    return Err("vsock timesync panicked".into());
                }
            };
        }
        let stopped = self.workers_stopped();
        if stopped {
            if let Some(reaper) = &mut self.parked_reaper {
                reaper.drain_releases();
            }
        }
        Ok(stopped)
    }

    fn workers_stopped(&self) -> bool {
        let stopped = self.worker.is_none() && self.reaper.is_none();
        #[cfg(target_os = "macos")]
        let stopped = stopped && self.timesync.is_none();
        stopped
    }

    pub fn thaw(&mut self) -> Result<(), String> {
        if let Some(fault) = self.worker_fault {
            return Err(fault.into());
        }
        if !self.workers_stopped() {
            return Err("vsock freeze still pending".into());
        }
        let _ = self.stopfd.read();
        self.stop.store(false, Ordering::Release);
        if let Some(worker) = self.parked_worker.take() {
            self.worker = Some(worker.run());
        }
        if let Some(reaper) = self.parked_reaper.take() {
            self.reaper = Some(reaper.run());
        }
        #[cfg(target_os = "macos")]
        if let Some(timesync) = self.parked_timesync.take() {
            self.timesync = Some(timesync.run());
        }
        Ok(())
    }

    /// Advisory while running; checked again after all workers are frozen.
    /// Never consumes a response, accepts a connection or evicts a proxy.
    pub(super) fn snapshot_blocker(&self) -> Result<Option<String>, String> {
        if let Some(fault) = self.worker_fault {
            return Err(fault.into());
        }
        let proxies = match self.proxy_map.try_read() {
            Ok(proxies) => proxies,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(Some("proxy_map_busy".into())),
            Err(_) => return Err("vsock proxy map poisoned".into()),
        };
        let mut active = 0;
        let mut closed = 0;
        let mut reserved = std::collections::HashSet::new();
        let mut listeners = 0;
        let mut pending_accepts = 0;
        let mut unbound_listeners = 0;
        for (&id, proxy) in proxies.iter() {
            let proxy = match proxy.try_lock() {
                Ok(proxy) => proxy,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(Some("proxy_busy".into())),
                Err(_) => return Err("vsock proxy poisoned".into()),
            };
            if let Some((port, path)) = proxy.snapshot_listener() {
                let expected_id = ((port as u64) << 32) | defs::TSI_PROXY_PORT as u64;
                let bound = self.tsi_flags.is_empty()
                    && id == expected_id
                    && proxy.id() == id
                    && self
                        .unix_ipc_port_map
                        .as_ref()
                        .and_then(|m| m.get(&port))
                        .is_some_and(|(configured, listen)| *listen && configured == path);
                if !bound {
                    unbound_listeners += 1;
                    continue;
                }
                // A readable listening socket has an unaccepted external
                // connection. Do not snapshot it or consume it to fake idle.
                let mut fd = libc::pollfd {
                    fd: proxy.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let result = unsafe { libc::poll(&mut fd, 1, 0) };
                if result < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        return Ok(Some("listener_poll_interrupted".into()));
                    }
                    return Err(format!("vsock listener poll failed: {error}"));
                }
                if fd.fd < 0 || fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    return Err("vsock listener invalid or closed".into());
                }
                if fd.revents != 0 {
                    pending_accepts += 1;
                }
                listeners += 1;
            } else if proxy.closed_reverse_unix() && self.configured_reverse_id(id) {
                reserved.insert(id);
            } else if proxy.status() == super::proxy::ProxyStatus::Closed {
                closed += 1;
            } else {
                active += 1;
            }
        }
        let rxq = match self.rxq.try_lock() {
            Ok(rxq) => rxq,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(Some("responses_busy".into())),
            Err(_) => return Err("vsock responses poisoned".into()),
        };
        let reaper_state = if self.parked_reaper.is_some() {
            "parked"
        } else if self.reaper.is_some() {
            "running_counts_unavailable"
        } else {
            "inactive"
        };
        let (retiring, release_queue) = self.parked_reaper.as_ref().map_or((0, 0), |r| r.pending());
        // The running probe cannot inspect the reaper. Frozen capture repeats
        // this check with both workers parked and their release queue drained.
        let reservations_match =
            self.parked_reaper
                .as_ref()
                .map_or(self.reaper.is_some() || reserved.is_empty(), |r| {
                    retiring == reserved.len()
                        && r.reservations().all(|(id, _)| reserved.contains(&id))
                });
        if active + closed + pending_accepts + unbound_listeners + rxq.len() + release_queue != 0
            || !reservations_match
            || !rxq.is_synced()
        {
            return Ok(Some(format!(
                "active={active} closed={closed} reserved={} configured_listeners={listeners} pending_accepts={pending_accepts} unbound_listeners={unbound_listeners} responses={} responses_synced={} reaper={reaper_state} retiring={retiring} release_queue={release_queue}",
                reserved.len(),
                rxq.len(),
                rxq.is_synced()
            )));
        }
        Ok(None)
    }

    pub fn capture_state(&self, live_fork: bool) -> Result<VsockSnapshot, String> {
        if let Some(fault) = self.worker_fault {
            return Err(fault.into());
        }
        if self.mem.is_some() && (!self.stop.load(Ordering::Acquire) || !self.workers_stopped()) {
            return Err("vsock workers must be frozen".into());
        }
        if live_fork {
            if let Some(blocker) = self.snapshot_blocker()? {
                return Err(format!("vsock snapshot not quiescent: {blocker}"));
            }
        } else if !self.proxy_map.try_read().map_err(|_| "vsock proxies busy")?.is_empty()
            || !self.rxq.try_lock().map_err(|_| "vsock responses busy")?.is_empty()
            || self.parked_reaper.as_ref().is_some_and(|r| r.pending() != (0, 0))
        {
            return Err("vsock snapshot requires no connections, listeners or pending responses".into());
        }
        Ok(VsockSnapshot {
            cid: self.cid,
            host_port_map: self.host_port_map.clone(),
            unix_ipc_port_map: self.unix_ipc_port_map.clone(),
            tsi_flags: self.tsi_flags.bits(),
            closed_reverse_ports: self
                .parked_reaper
                .iter()
                .flat_map(|r| r.reservations())
                .collect(),
        })
    }

    fn configured_reverse_id(&self, id: u64) -> bool {
        self.tsi_flags.is_empty()
            && (1024..u32::MAX).contains(&(id as u32))
            && self
                .unix_ipc_port_map
                .as_ref()
                .and_then(|m| m.get(&((id >> 32) as u32)))
                .is_some_and(|(_, listen)| *listen)
    }

    pub fn restore_state(&mut self, saved: &VsockSnapshot) -> Result<(), String> {
        if self.mem.is_some()
            || self.cid != saved.cid
            || self.host_port_map != saved.host_port_map
            || self.unix_ipc_port_map != saved.unix_ipc_port_map
            || self.tsi_flags.bits() != saved.tsi_flags
        {
            return Err("vsock configuration or lifecycle mismatch".into());
        }
        let mut seen = std::collections::HashSet::new();
        for &(id, remaining) in &saved.closed_reverse_ports {
            if !self.configured_reverse_id(id)
                || remaining > super::reaper::TIMEOUT
                || !seen.insert(id)
            {
                return Err("invalid vsock closed port reservation".into());
            }
        }
        self.restored_ports.clone_from(&saved.closed_reverse_ports);
        Ok(())
    }

    pub(crate) fn has_pending_rx(&self) -> bool {
        !self.rxq.lock().unwrap().is_empty()
    }

    pub(crate) fn recv_pkt(&mut self, pkt: &mut VsockPacket) -> super::Result<()> {
        debug!("recv_stream_pkt");
        if self.rxq.lock().unwrap().is_empty() {
            return Err(VsockError::NoData);
        }

        if let Some(rx) = self.rxq.lock().unwrap().pop() {
            rx_to_pkt(self.cid, rx, pkt);
        }

        Ok(())
    }

    fn push_packet(&self, rx: MuxerRx) {
        let mem = match self.mem.as_ref() {
            Some(m) => m,
            None => {
                error!("proxy creation without mem");
                return;
            }
        };
        let queue_mutex = match self.queue.as_ref() {
            Some(q) => q,
            None => {
                error!("stream proxy creation without stream queue");
                return;
            }
        };

        let mut queue = queue_mutex.lock().unwrap();
        if let Some(head) = queue.pop(mem) {
            if let Ok(mut pkt) = VsockPacket::from_rx_virtq_head(&head) {
                rx_to_pkt(self.cid, rx, &mut pkt);
                if let Err(e) = queue.add_used(mem, head.index, pkt.hdr().len() as u32 + pkt.len())
                {
                    error!("failed to add used elements to the queue: {e:?}");
                }
            }
        } else {
            debug!("guest RX queue has no descriptors; deferring packet to rxq");
            drop(queue);
            self.rxq.lock().unwrap().push(rx);
        }
    }

    pub fn update_polling(&self, id: u64, fd: RawFd, evset: EventSet) {
        debug!("update_polling id={id} fd={fd:?} evset={evset:?}");
        let _ = self
            .epoll
            .ctl(ControlOperation::Delete, fd, &EpollEvent::default());
        if !evset.is_empty() {
            let _ = self
                .epoll
                .ctl(ControlOperation::Add, fd, &EpollEvent::new(evset, id));
        }
    }

    fn process_proxy_update(&self, id: u64, update: ProxyUpdate) {
        if let Some(polling) = update.polling {
            self.update_polling(polling.0, polling.1, polling.2);
        }
        // Delete the old fd from epoll before close permits its number to be reused.
        drop(update.retired_fd);

        match update.remove_proxy {
            ProxyRemoval::Keep => {}
            ProxyRemoval::Immediate => {
                info!("immediately removing proxy: {id}");
                self.proxy_map.write().unwrap().remove(&id);
            }
            ProxyRemoval::Deferred => {
                info!("deferring proxy removal: {id}");
                if let Some(reaper_sender) = &self.reaper_sender {
                    if reaper_sender.send(id).is_err() {
                        self.proxy_map.write().unwrap().remove(&id);
                    }
                }
            }
        }

        if update.signal_queue {
            if let Some(interrupt) = &self.interrupt {
                interrupt.signal_used_queue();
            }
        }
    }

    fn process_proxy_create(&self, pkt: &VsockPacket) {
        debug!("proxy create request");
        if let Some(req) = pkt.read_proxy_create() {
            debug!(
                "proxy create request: peer_port={}, type={}",
                req.peer_port, req._type
            );
            let mem = match self.mem.as_ref() {
                Some(m) => m,
                None => {
                    error!("proxy creation without mem");
                    return;
                }
            };
            let queue = match self.queue.as_ref() {
                Some(q) => q,
                None => {
                    error!("stream proxy creation without stream queue");
                    return;
                }
            };
            match req._type {
                defs::SOCK_STREAM => {
                    debug!("proxy create stream");
                    let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
                    if req.family as i32 == libc::AF_UNIX
                        && !self.tsi_flags.contains(TsiFlags::HIJACK_UNIX)
                    {
                        warn!("rejecting stream unix proxy because HIJACK_UNIX is disabled");
                        return;
                    }
                    if (req.family as i32 == libc::AF_INET || req.family as i32 == libc::AF_INET6)
                        && !self.tsi_flags.contains(TsiFlags::HIJACK_INET)
                    {
                        warn!("rejecting stream inet proxy because HIJACK_INET is disabled");
                        return;
                    }
                    match TsiStreamProxy::new(
                        id,
                        req.family,
                        defs::TSI_PROXY_PORT,
                        req.peer_port,
                        pkt.src_port(),
                        super::proxy::ProxyGuest {
                            cid: self.cid,
                            mem: mem.clone(),
                            queue: queue.clone(),
                            rxq: self.rxq.clone(),
                        },
                    ) {
                        Ok(proxy) => {
                            self.proxy_map
                                .write()
                                .unwrap()
                                .insert(id, Mutex::new(Box::new(proxy)));
                        }
                        Err(e) => debug!("error creating tcp proxy: {e}"),
                    }
                }
                defs::SOCK_DGRAM => {
                    debug!("proxy create dgram");
                    let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
                    if req.family as i32 == libc::AF_UNIX
                        && !self.tsi_flags.contains(TsiFlags::HIJACK_UNIX)
                    {
                        warn!("rejecting dgram unix proxy because HIJACK_UNIX is disabled");
                        return;
                    }
                    if (req.family as i32 == libc::AF_INET || req.family as i32 == libc::AF_INET6)
                        && !self.tsi_flags.contains(TsiFlags::HIJACK_INET)
                    {
                        warn!("rejecting dgram inet proxy because HIJACK_INET is disabled");
                        return;
                    }
                    match TsiDgramProxy::new(
                        id,
                        self.cid,
                        req.family,
                        req.peer_port,
                        mem.clone(),
                        queue.clone(),
                        self.rxq.clone(),
                    ) {
                        Ok(proxy) => {
                            self.proxy_map
                                .write()
                                .unwrap()
                                .insert(id, Mutex::new(Box::new(proxy)));
                        }
                        Err(e) => debug!("error creating udp proxy: {e}"),
                    }
                }
                _ => debug!("unknown type on connection request"),
            };
        }
    }

    fn process_connect(&self, pkt: &VsockPacket) {
        debug!("proxy connect request");
        if let Some(req) = pkt.read_connect_req() {
            let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
            debug!("proxy connect request: id={id}");
            match self.proxy_map.read().unwrap().get(&id) {
                Some(proxy) => {
                    self.process_proxy_update(id, proxy.lock().unwrap().connect(pkt, req));
                }
                None => self.push_packet(MuxerRx::ConnResponse {
                    local_port: pkt.dst_port(),
                    peer_port: pkt.src_port(),
                    result: -libc::ECONNREFUSED,
                }),
            }
        }
    }

    fn process_getname(&self, pkt: &VsockPacket) {
        debug!("new getname request");
        if let Some(req) = pkt.read_getname_req() {
            let id = ((req.peer_port as u64) << 32) | (req.local_port as u64);
            debug!(
                "new getname request: id={}, peer_port={}, local_port={}",
                id, req.peer_port, req.local_port
            );

            match self.proxy_map.read().unwrap().get(&id) {
                Some(proxy) => proxy.lock().unwrap().getpeername(pkt),
                None => self.push_packet(MuxerRx::GetnameResponse {
                    local_port: pkt.dst_port(),
                    peer_port: pkt.src_port(),
                    data: TsiGetnameRsp {
                        result: -libc::EINVAL,
                        addr_len: 0,
                        addr: SocketAddrV4::new(Ipv4Addr::new(0, 0, 0, 0), 0).into(),
                    },
                }),
            }
        }
    }

    fn process_sendto_addr(&self, pkt: &VsockPacket) {
        debug!("new DGRAM sendto addr: src={}", pkt.src_port());
        if let Some(req) = pkt.read_sendto_addr() {
            let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
            debug!("new DGRAM sendto addr: id={id}");
            let update = self
                .proxy_map
                .read()
                .unwrap()
                .get(&id)
                .map(|proxy| proxy.lock().unwrap().sendto_addr(req));

            if let Some(update) = update {
                self.process_proxy_update(id, update);
            }
        }
    }

    fn process_sendto_data(&self, pkt: &VsockPacket) {
        let id = ((pkt.src_port() as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
        debug!("DGRAM sendto data: id={} src={}", id, pkt.src_port());
        if let Some(proxy) = self.proxy_map.read().unwrap().get(&id) {
            proxy.lock().unwrap().sendto_data(pkt);
        }
    }

    fn process_listen_request(&self, pkt: &VsockPacket) {
        debug!("DGRAM listen request: src={}", pkt.src_port());
        if let Some(req) = pkt.read_listen_req() {
            let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
            debug!("DGRAM listen request: id={id}");
            match self.proxy_map.read().unwrap().get(&id) {
                Some(proxy) => self.process_proxy_update(
                    id,
                    proxy.lock().unwrap().listen(pkt, req, &self.host_port_map),
                ),
                None => self.push_packet(MuxerRx::ListenResponse {
                    local_port: pkt.dst_port(),
                    peer_port: pkt.src_port(),
                    result: -libc::EPERM,
                }),
            };
        }
    }

    fn process_accept_request(&self, pkt: &VsockPacket) {
        debug!("DGRAM accept request: src={}", pkt.src_port());
        if let Some(req) = pkt.read_accept_req() {
            let id = ((req.peer_port as u64) << 32) | (defs::TSI_PROXY_PORT as u64);
            debug!("DGRAM accept request: id={id}");
            match self.proxy_map.read().unwrap().get(&id) {
                Some(proxy) => self.process_proxy_update(id, proxy.lock().unwrap().accept(req)),
                None => self.push_packet(MuxerRx::AcceptResponse {
                    local_port: pkt.dst_port(),
                    peer_port: pkt.src_port(),
                    result: -libc::EINVAL,
                }),
            }
        }
    }

    fn process_proxy_release(&self, pkt: &VsockPacket) {
        debug!("DGRAM release request: src={}", pkt.src_port());
        if let Some(req) = pkt.read_release_req() {
            let id = ((req.peer_port as u64) << 32) | (req.local_port as u64);
            debug!(
                "DGRAM release request: id={} local_port={} peer_port={}",
                id, req.local_port, req.peer_port
            );
            let update = if let Some(proxy) = self.proxy_map.read().unwrap().get(&id) {
                Some(proxy.lock().unwrap().release())
            } else {
                debug!(
                    "release without proxy: id={}, proxies={}",
                    id,
                    self.proxy_map.read().unwrap().len()
                );
                None
            };

            if let Some(update) = update {
                self.process_proxy_update(id, update);
            }
        }
        debug!(
            "DGRAM release request: proxies={}",
            self.proxy_map.read().unwrap().len()
        );
    }

    fn process_dgram_rw(&self, pkt: &VsockPacket) {
        debug!("DGRAM OP_RW");
        let id = ((pkt.src_port() as u64) << 32) | (defs::TSI_PROXY_PORT as u64);

        if let Some(proxy_lock) = self.proxy_map.read().unwrap().get(&id) {
            debug!("DGRAM allowing OP_RW for {}", pkt.src_port());
            let mut proxy = proxy_lock.lock().unwrap();
            let update = proxy.sendmsg(pkt);
            self.process_proxy_update(id, update);
        } else {
            debug!("DGRAM ignoring OP_RW for {}", pkt.src_port());
        }
    }

    pub(crate) fn send_dgram_pkt(&mut self, pkt: &VsockPacket) -> super::Result<()> {
        debug!(
            "send_dgram_pkt: src_port={} dst_port={}",
            pkt.src_port(),
            pkt.dst_port()
        );

        if pkt.dst_cid() != uapi::VSOCK_HOST_CID {
            debug!("dropping guest packet for unknown CID: {:?}", pkt.hdr());
            return Ok(());
        }

        match pkt.dst_port() {
            defs::TSI_PROXY_CREATE if self.tsi_flags.tsi_enabled() => {
                self.process_proxy_create(pkt)
            }
            defs::TSI_CONNECT if self.tsi_flags.tsi_enabled() => self.process_connect(pkt),
            defs::TSI_GETNAME if self.tsi_flags.tsi_enabled() => self.process_getname(pkt),
            defs::TSI_SENDTO_ADDR if self.tsi_flags.tsi_enabled() => self.process_sendto_addr(pkt),
            defs::TSI_SENDTO_DATA if self.tsi_flags.tsi_enabled() => self.process_sendto_data(pkt),
            defs::TSI_LISTEN if self.tsi_flags.tsi_enabled() => self.process_listen_request(pkt),
            defs::TSI_ACCEPT if self.tsi_flags.tsi_enabled() => self.process_accept_request(pkt),
            defs::TSI_PROXY_RELEASE if self.tsi_flags.tsi_enabled() => {
                self.process_proxy_release(pkt)
            }
            _ => {
                if pkt.op() == uapi::VSOCK_OP_RW {
                    self.process_dgram_rw(pkt);
                } else {
                    error!("unexpected dgram pkt: {}", pkt.op());
                }
            }
        }

        Ok(())
    }

    fn process_op_request(&mut self, pkt: &VsockPacket) {
        debug!("OP_REQUEST");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        let mut proxy_map = self.proxy_map.write().unwrap();

        if let Some(proxy) = proxy_map.get(&id) {
            let update = proxy.lock().unwrap().confirm_connect(pkt);
            drop(proxy_map);
            if let Some(update) = update {
                self.process_proxy_update(id, update);
            }
        } else if let Some(ref mut ipc_map) = &mut self.unix_ipc_port_map {
            if let Some((path, listen)) = ipc_map.get(&pkt.dst_port()) {
                let mem = self.mem.as_ref().unwrap();
                let queue = self.queue.as_ref().unwrap();
                if *listen {
                    warn!("Trying to connect a socket that is listening, sending rst");
                    let rx = MuxerRx::Reset {
                        local_port: pkt.dst_port(),
                        peer_port: pkt.src_port(),
                    };
                    push_packet(self.cid, rx, &self.rxq, queue, mem);
                    return;
                }
                let rxq = self.rxq.clone();

                let Ok(mut unix) = UnixProxy::new(
                    id,
                    pkt.dst_port(),
                    pkt.src_port(),
                    super::proxy::ProxyGuest {
                        cid: self.cid,
                        mem: mem.clone(),
                        queue: queue.clone(),
                        rxq,
                    },
                    path.to_path_buf(),
                ) else {
                    let rx = MuxerRx::Reset {
                        local_port: pkt.dst_port(),
                        peer_port: pkt.src_port(),
                    };
                    push_packet(self.cid, rx, &self.rxq, queue, mem);
                    return;
                };
                let tsi = TsiConnectReq {
                    peer_port: 0,
                    addr: SocketAddrV4::new(Ipv4Addr::new(0, 0, 0, 0), 0).into(),
                };
                let update = unix.connect(pkt, tsi);
                let update = unix.confirm_connect(pkt).unwrap_or(update);
                proxy_map.insert(id, Mutex::new(Box::new(unix)));
                drop(proxy_map);
                self.process_proxy_update(id, update);
                return;
            }
        }
        if pkt.dst_port() == defs::DIRECT_INET_PORT {
            let rx = MuxerRx::Reset {
                local_port: pkt.dst_port(),
                peer_port: pkt.src_port(),
            };
            push_packet(
                self.cid,
                rx,
                &self.rxq,
                self.queue.as_ref().unwrap(),
                self.mem.as_ref().unwrap(),
            );
        }
    }

    fn process_op_response(&self, pkt: &VsockPacket) {
        debug!("OP_RESPONSE");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        let update = self
            .proxy_map
            .read()
            .unwrap()
            .get(&id)
            .map(|proxy| {
                let mut proxy = proxy.lock().unwrap();
                let mut update = proxy.process_op_response(pkt);
                if let Some((id, fd, events)) = update.polling.take() {
                    self.update_polling(id, fd, events);
                }
                update
            });
        update
            .as_ref()
            .and_then(|u| u.push_accept)
            .and_then(|(_id, parent_id)| {
                self.proxy_map
                    .read()
                    .unwrap()
                    .get(&parent_id)
                    .map(|proxy| proxy.lock().unwrap().enqueue_accept())
            });

        if let Some(update) = update {
            self.process_proxy_update(id, update);
        }
    }

    fn process_op_shutdown(&self, pkt: &VsockPacket) {
        debug!("OP_SHUTDOWN");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        if let Some(proxy) = self.proxy_map.read().unwrap().get(&id) {
            proxy.lock().unwrap().shutdown(pkt);
        }
    }

    fn process_op_credit_update(&self, pkt: &VsockPacket) {
        debug!("OP_CREDIT_UPDATE");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        let update = self
            .proxy_map
            .read()
            .unwrap()
            .get(&id)
            .map(|proxy| {
                let mut proxy = proxy.lock().unwrap();
                let mut update = proxy.update_peer_credit(pkt);
                if let Some((id, fd, events)) = update.polling.take() {
                    self.update_polling(id, fd, events);
                }
                update
            });
        if let Some(update) = update {
            self.process_proxy_update(id, update);
        }
    }

    fn process_stream_rw(&self, pkt: &VsockPacket) {
        debug!("OP_RW");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        let update = self.proxy_map.read().unwrap().get(&id).map(|proxy_lock| {
            let mut proxy = proxy_lock.lock().unwrap();
            let mut update = proxy.sendmsg(pkt);
            if let Some((id, fd, events)) = update.polling.take() {
                self.update_polling(id, fd, events);
            }
            update
        });
        if let Some(update) = update {
            self.process_proxy_update(id, update);
        } else {
            debug!("invalid OP_RW for {}, sending reset", pkt.src_port());
            let mem = match self.mem.as_ref() {
                Some(m) => m,
                None => {
                    warn!("OP_RW without mem");
                    return;
                }
            };
            let queue = match self.queue.as_ref() {
                Some(q) => q,
                None => {
                    warn!("OP_RW without queue");
                    return;
                }
            };

            // This response goes to the connection.
            let rx = MuxerRx::Reset {
                local_port: pkt.dst_port(),
                peer_port: pkt.src_port(),
            };
            push_packet(self.cid, rx, &self.rxq, queue, mem);
        }
    }

    fn process_stream_rst(&self, pkt: &VsockPacket) {
        debug!("OP_RST");
        let id: u64 = ((pkt.src_port() as u64) << 32) | (pkt.dst_port() as u64);
        let update = if let Some(proxy_lock) = self.proxy_map.read().unwrap().get(&id) {
            debug!(
                "allowing OP_RST: id={} src={} dst={}",
                id,
                pkt.src_port(),
                pkt.dst_port()
            );
            Some(proxy_lock.lock().unwrap().release())
        } else {
            debug!("invalid OP_RST for {}", pkt.src_port());
            None
        };

        if let Some(update) = update {
            self.process_proxy_update(id, update);
        }
    }

    pub(crate) fn send_stream_pkt(&mut self, pkt: &VsockPacket) -> super::Result<()> {
        debug!(
            "send_pkt: src_port={} dst_port={}, op={}",
            pkt.src_port(),
            pkt.dst_port(),
            pkt.op()
        );

        if pkt.dst_cid() != uapi::VSOCK_HOST_CID {
            debug!("dropping guest packet for unknown CID: {:?}", pkt.hdr());
            return Ok(());
        }

        match pkt.op() {
            uapi::VSOCK_OP_REQUEST => self.process_op_request(pkt),
            uapi::VSOCK_OP_RESPONSE => self.process_op_response(pkt),
            uapi::VSOCK_OP_SHUTDOWN => self.process_op_shutdown(pkt),
            uapi::VSOCK_OP_CREDIT_UPDATE => self.process_op_credit_update(pkt),
            uapi::VSOCK_OP_RW => self.process_stream_rw(pkt),
            uapi::VSOCK_OP_RST => self.process_stream_rst(pkt),
            _ => warn!("stream: unhandled op={}", pkt.op()),
        }
        Ok(())
    }
}

impl Drop for VsockMuxer {
    fn drop(&mut self) {
        let _ = self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(reaper) = self.reaper.take() {
            let _ = reaper.join();
        }
        #[cfg(target_os = "macos")]
        if let Some(timesync) = self.timesync.take() {
            let _ = timesync.join();
        }
    }
}

#[cfg(test)]
mod snapshot_channel_tests {
    use super::super::proxy::{ProxyGuest, ProxyStatus};
    use super::super::unix::UnixAcceptorProxy;
    use super::*;
    use std::os::unix::net::UnixStream;
    use vm_memory::GuestAddress;

    fn listener() -> (VsockMuxer, tempfile::TempDir, PathBuf) {
        // Short path also fits macOS sockaddr_un.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("ctl.sock");
        let port = 1025;
        let id = ((port as u64) << 32) | defs::TSI_PROXY_PORT as u64;
        let mux = VsockMuxer::new(
            3,
            None,
            Some(HashMap::from([(port, (path.clone(), true))])),
            TsiFlags::empty(),
        );
        mux.proxy_map.write().unwrap().insert(
            id,
            Mutex::new(Box::new(UnixAcceptorProxy::new(id, &path, port).unwrap())),
        );
        (mux, dir, path)
    }

    #[test]
    fn snapshot_channel_keeps_only_bound_idle_listener_and_rebinds_child() {
        let (mux, _dir, path) = listener();
        assert!(mux.snapshot_blocker().unwrap().is_none());
        assert!(mux.capture_state(false).unwrap_err().contains("listeners"));
        let mut state = mux.capture_state(true).unwrap();
        let child = path.with_file_name("child.sock");
        assert!(state.rebind_listener(1025, &path, &child).unwrap());
        let mut fresh = VsockMuxer::new(
            3,
            None,
            Some(HashMap::from([(1025, (child, true))])),
            TsiFlags::empty(),
        );
        fresh.restore_state(&state).unwrap();
        // Capture did not close the source listener.
        let _peer = UnixStream::connect(path).unwrap();
        assert!(mux
            .snapshot_blocker()
            .unwrap()
            .unwrap()
            .contains("pending_accepts=1"));
    }

    #[test]
    fn snapshot_channel_rejects_pending_accept_without_consuming_it() {
        let (mux, _dir, path) = listener();
        let _peer = UnixStream::connect(path).unwrap();
        for _ in 0..2 {
            assert!(mux
                .capture_state(true)
                .unwrap_err()
                .contains("pending_accepts=1"));
        }
        assert_eq!(mux.proxy_map.read().unwrap().len(), 1);
    }

    #[test]
    fn snapshot_channel_rejects_unbound_and_wrong_identity_listener() {
        let (mut mux, _dir, _path) = listener();
        mux.unix_ipc_port_map
            .as_mut()
            .unwrap()
            .get_mut(&1025)
            .unwrap()
            .1 = false;
        assert!(mux
            .capture_state(true)
            .unwrap_err()
            .contains("unbound_listeners=1"));
        mux.unix_ipc_port_map
            .as_mut()
            .unwrap()
            .get_mut(&1025)
            .unwrap()
            .1 = true;
        let mut proxies = mux.proxy_map.write().unwrap();
        let id = *proxies.keys().next().unwrap();
        let proxy = proxies.remove(&id).unwrap();
        proxies.insert(id + 1, proxy);
        drop(proxies);
        assert!(mux
            .capture_state(true)
            .unwrap_err()
            .contains("unbound_listeners=1"));
    }

    #[test]
    fn snapshot_channel_does_not_allow_tsi_or_changed_listener_path() {
        let (mut mux, _dir, path) = listener();
        mux.tsi_flags = TsiFlags::HIJACK_INET;
        assert!(mux
            .capture_state(true)
            .unwrap_err()
            .contains("unbound_listeners=1"));
        mux.tsi_flags = TsiFlags::empty();
        mux.unix_ipc_port_map
            .as_mut()
            .unwrap()
            .get_mut(&1025)
            .unwrap()
            .0 = path.with_file_name("different.sock");
        assert!(mux
            .capture_state(true)
            .unwrap_err()
            .contains("unbound_listeners=1"));
    }

    #[test]
    fn snapshot_channel_rejects_responses_and_release_queue() {
        let (mut mux, _dir, _path) = listener();
        mux.rxq.lock().unwrap().push(MuxerRx::Reset {
            local_port: 1,
            peer_port: 2,
        });
        assert!(mux.capture_state(true).unwrap_err().contains("responses=1"));
        assert_eq!(mux.rxq.lock().unwrap().len(), 1);
        mux.rxq.lock().unwrap().pop();
        let (tx, rx) = unbounded();
        tx.send(77).unwrap();
        mux.parked_reaper = Some(ReaperThread::new(
            rx,
            mux.proxy_map.clone(),
            mux.stop.clone(),
        ));
        assert!(mux.capture_state(true).unwrap_err().contains("release_queue=1"));
    }

    #[test]
    fn snapshot_channel_restores_only_closed_reverse_port_reservations() {
        use crate::devices::legacy::DummyIrqChip;
        use std::time::Duration;

        let (mut source, _dir, path) = listener();
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap();
        let queue = Arc::new(Mutex::new(VirtQueue::new(256)));
        let guest = ProxyGuest {
            cid: 3,
            mem: mem.clone(),
            queue: queue.clone(),
            rxq: source.rxq.clone(),
        };
        let id = (1025_u64 << 32) | 4000;
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut proxy = UnixProxy::new_reverse(id, 4000, 1025, Some(socket.into()), guest);
        proxy.status = ProxyStatus::Connected;
        drop(proxy.release());
        source
            .proxy_map
            .write()
            .unwrap()
            .insert(id, Mutex::new(Box::new(proxy)));
        let (_tx, rx) = unbounded();
        let mut reaper = ReaperThread::new(rx, source.proxy_map.clone(), source.stop.clone());
        reaper.reserve(id + 1, Duration::from_secs(4));
        source.parked_reaper = Some(reaper);
        assert!(
            source.capture_state(true).is_err(),
            "reaper must own the same port"
        );
        let mut reaper =
            ReaperThread::new(unbounded().1, source.proxy_map.clone(), source.stop.clone());
        reaper.reserve(id, Duration::from_secs(4));
        source.parked_reaper = Some(reaper);

        let mut saved = source.capture_state(true).unwrap();
        assert_eq!(saved.closed_reverse_ports.len(), 1);
        let (saved_id, remaining) = saved.closed_reverse_ports[0];
        assert_eq!(saved_id, id);
        assert!(remaining > Duration::ZERO && remaining <= Duration::from_secs(4));
        assert!(source.proxy_map.read().unwrap()[&id]
            .lock()
            .unwrap()
            .closed_reverse_unix());

        let child_path = path.with_file_name("child.sock");
        saved.rebind_listener(1025, &path, &child_path).unwrap();
        let mut child = VsockMuxer::new(
            3,
            None,
            Some(HashMap::from([(1025, (child_path, true))])),
            TsiFlags::empty(),
        );
        saved.closed_reverse_ports.push((id, remaining));
        assert!(
            child.restore_state(&saved).is_err(),
            "duplicate reservation"
        );
        saved.closed_reverse_ports.pop();
        child.restore_state(&saved).unwrap();
        let interrupt = InterruptTransport::new(DummyIrqChip::new().into(), "test".into()).unwrap();
        child.activate(mem.clone(), queue, interrupt, true);
        // Replay late stream packets against both copies of the same closed ID.
        use crate::devices::virtio::{Descriptor, DescriptorChain};
        use vm_memory::Bytes;
        mem.write_obj(
            Descriptor {
                addr: 4096,
                len: 64,
                flags: 0,
                next: 0,
            },
            GuestAddress(0),
        )
        .unwrap();
        let chain = DescriptorChain::checked_new(&mem, GuestAddress(0), 1, 0).unwrap();
        let mut packet = VsockPacket::from_tx_virtq_head(&chain).unwrap();
        packet
            .set_src_port(1025)
            .set_dst_port(4000)
            .set_dst_cid(uapi::VSOCK_HOST_CID);
        for mux in [&mut source, &mut child] {
            for op in [
                uapi::VSOCK_OP_REQUEST,
                uapi::VSOCK_OP_RESPONSE,
                uapi::VSOCK_OP_RW,
                uapi::VSOCK_OP_CREDIT_UPDATE,
                uapi::VSOCK_OP_SHUTDOWN,
            ] {
                packet.set_op(op);
                mux.send_stream_pkt(&packet).unwrap();
            }
            assert!(!mux.has_pending_rx());
        }

        let map = child.proxy_map.read().unwrap();
        let proxy = map[&id].lock().unwrap();
        assert!(proxy.closed_reverse_unix());
        assert_eq!(proxy.as_raw_fd(), -1);
        drop(proxy);
        drop(map);
        let restored = child.capture_state(true).unwrap();
        assert_eq!(restored.closed_reverse_ports[0].0, id);
        assert!(restored.closed_reverse_ports[0].1 <= remaining);
    }

    #[test]
    fn snapshot_channel_rejects_live_connections_and_closed_tombstones() {
        let (mux, _dir, path) = listener();
        let guest = ProxyGuest {
            cid: 3,
            mem: GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap(),
            queue: Arc::new(Mutex::new(VirtQueue::new(256))),
            rxq: mux.rxq.clone(),
        };
        let mut proxy = UnixProxy::new(77, 1026, 1025, guest, path).unwrap();
        proxy.status = ProxyStatus::Connected;
        mux.proxy_map
            .write()
            .unwrap()
            .insert(77, Mutex::new(Box::new(proxy)));
        assert!(mux.capture_state(true).unwrap_err().contains("active=1"));
        mux.proxy_map.read().unwrap()[&77].lock().unwrap().release();
        assert!(mux.capture_state(true).unwrap_err().contains("closed=1"));
        // Simulate only the reaper's normal removal, not capture deleting it.
        mux.proxy_map.write().unwrap().remove(&77);
        assert!(mux.capture_state(true).is_ok());
    }

    #[test]
    fn snapshot_channel_preserves_worker_and_lock_protection() {
        let (mut mux, _dir, _path) = listener();
        let guard = mux.rxq.lock().unwrap();
        assert_eq!(
            mux.snapshot_blocker().unwrap().as_deref(),
            Some("responses_busy")
        );
        drop(guard);
        mux.mem = Some(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap());
        assert_eq!(
            mux.capture_state(true).unwrap_err(),
            "vsock workers must be frozen"
        );
        mux.mem = None;
        mux.worker_fault = Some("vsock muxer panicked");
        assert!(mux.snapshot_blocker().unwrap_err().contains("panicked"));
    }
}
