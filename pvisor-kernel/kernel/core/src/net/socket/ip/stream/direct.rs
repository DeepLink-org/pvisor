// SPDX-License-Identifier: MPL-2.0

use core::{net::SocketAddrV4, sync::atomic::AtomicBool};

use aster_bigtcp::wire::IpEndpoint;

use super::ring::SharedRing;
use crate::{
    events::IoEvents,
    net::{
        iface::BoundTcpPort,
        socket::{
            util::{RecvFlags, SendFlags, SockShutdownCmd},
            vsock::DirectConnection,
        },
    },
    prelude::*,
    util::{MultiRead, MultiWrite},
};

#[derive(Clone, Copy)]
pub(super) struct Route {
    pub(super) server: bool,
    pub(super) local: IpEndpoint,
    pub(super) remote: IpEndpoint,
}

impl Route {
    pub(super) fn configured() -> Option<Self> {
        let argument = ostd::boot::boot_info()
            .kernel_cmdline
            .split_ascii_whitespace()
            .take_while(|arg| *arg != "--")
            .find_map(|arg| arg.strip_prefix("pvisor_direct_inet="))?;
        let (role, endpoints) = argument.split_once(',')?;
        let (local, remote) = endpoints.split_once(',')?;
        let local = local.parse::<SocketAddrV4>().ok()?;
        let remote = remote.parse::<SocketAddrV4>().ok()?;
        Some(Self {
            server: match role {
                "listen" => true,
                "connect" => false,
                _ => return None,
            },
            local: IpEndpoint::new((*local.ip()).into(), local.port()),
            remote: IpEndpoint::new((*remote.ip()).into(), remote.port()),
        })
    }
}

pub(super) struct DirectStream {
    pub(super) route: Route,
    pub(super) connection: Mutex<DirectConnection>,
    pub(super) bound_port: Option<BoundTcpPort>,
    pub(super) fresh: AtomicBool,
    pub(super) ring: Option<SharedRing>,
}

impl DirectStream {
    pub(super) fn try_recv(&self, writer: &mut dyn MultiWrite, flags: RecvFlags) -> Result<usize> {
        let mut connection = self.connection.lock();
        if let Some(ring) = &self.ring {
            ring.recv(&mut connection, writer, flags)
        } else {
            connection.try_recv(writer, flags)
        }
    }

    pub(super) fn try_send(&self, reader: &mut dyn MultiRead, flags: SendFlags) -> Result<usize> {
        let mut connection = self.connection.lock();
        if let Some(ring) = &self.ring {
            ring.send(&mut connection, reader)
        } else {
            connection.try_send(reader, flags)
        }
    }

    pub(super) fn check_io_events(&self) -> IoEvents {
        let connection = self.connection.lock();
        if let Some(ring) = &self.ring {
            ring.events(&connection)
        } else {
            connection.check_io_events()
        }
    }

    pub(super) fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()> {
        let mut connection = self.connection.lock();
        if let Some(ring) = &self.ring {
            ring.shutdown(&mut connection, cmd);
            Ok(())
        } else {
            connection.shutdown(cmd)
        }
    }
}
