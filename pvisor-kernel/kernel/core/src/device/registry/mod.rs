// SPDX-License-Identifier: MPL-2.0

use device_id::DeviceId;

use crate::{
    device::{Device, DeviceType},
    prelude::*,
};

pub mod char;

pub(crate) fn lookup(device_type: DeviceType, device_id: DeviceId) -> Option<Arc<dyn Device>> {
    match device_type {
        DeviceType::Char => char::lookup(device_id),
        DeviceType::Block => None,
    }
}
