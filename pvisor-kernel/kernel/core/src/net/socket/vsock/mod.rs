// SPDX-License-Identifier: MPL-2.0

//! This module defines vsock sockets.
//!
//! The vsock address family facilitates communication between virtual machines and the host they
//! are running on. This address family is used by guest agents and hypervisor services that need a
//! communications channel that is independent of virtual machine network configuration.
//!
//! The implementation is organized into three layers:
//! - The [_device layer_](`aster_virtio::device::socket`) provides the basic packet transmit and
//!   receive primitives.
//! - The [_transport layer_](`self::transport`) implements protocol logic such as connection and
//!   listener management.
//! - The [_socket layer_](`self::stream`) builds the Linux-compatible socket interface used by
//!   userspace-facing system calls.
//!

mod addr;
mod stream;
mod transport;

pub(crate) use addr::VsockSocketAddr;
pub(crate) use stream::VsockStreamSocket;
pub(super) use transport::{
    ConnectResult as DirectConnectResult, Connection as DirectConnection,
    Listener as DirectListener,
};

use crate::{prelude::*, process::signal::Pollee};

const DIRECT_INET_PORT: u32 = 0x5056_4950;

pub(super) fn direct_ring_enabled() -> bool {
    ostd::boot::boot_info()
        .kernel_cmdline
        .split_ascii_whitespace()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "pvisor_direct_ring=1")
}

pub(super) fn direct_connect(pollee: &Pollee) -> Result<DirectConnection> {
    transport::BoundPort::new_ephemeral()?
        .connect(
            VsockSocketAddr {
                cid: addr::VMADDR_CID_HOST,
                port: DIRECT_INET_PORT,
            },
            pollee,
        )
        .map_err(|(error, _)| error)
}

pub(super) fn direct_listen(backlog: usize, pollee: &Pollee) -> Result<DirectListener> {
    transport::BoundPort::new_exclusive(VsockSocketAddr {
        cid: addr::VMADDR_CID_ANY,
        port: DIRECT_INET_PORT,
    })?
    .listen(backlog, pollee)
    .map_err(|(error, _)| error)
}

pub(in crate::net) fn init() {
    transport::init();
}
