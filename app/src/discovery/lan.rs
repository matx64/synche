use super::SharedBook;
use super::dialer::DialerHandle;
use crate::identity::now_unix_ms;
use crate::model::DeviceId;
use futures::StreamExt;
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use std::net::SocketAddr;

pub async fn run(
    lookup: MdnsAddressLookup,
    local: DeviceId,
    book: SharedBook,
    dialer: DialerHandle,
) {
    let mut events = lookup.subscribe().await;
    while let Some(event) = events.next().await {
        match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                let device = DeviceId::from_bytes(*endpoint_info.endpoint_id.as_bytes());
                if device == local {
                    continue;
                }
                let addrs: Vec<SocketAddr> = endpoint_info.data.ip_addrs().copied().collect();
                let name = endpoint_info.data.user_data().map(|data| data.to_string());
                let fresh = book.lock().expect("address book lock").observe_lan(
                    device,
                    &addrs,
                    name,
                    now_unix_ms(),
                );
                if fresh {
                    dialer.wake(device);
                }
            }
            DiscoveryEvent::Expired { endpoint_id } => {
                let device = DeviceId::from_bytes(*endpoint_id.as_bytes());
                book.lock().expect("address book lock").expire_lan(&device);
            }
            _ => {}
        }
    }
}
