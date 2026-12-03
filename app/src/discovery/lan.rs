use super::SharedBook;
use super::dialer::DialerHandle;
use crate::model::DeviceId;
use crate::net::endpoint::LanEvents;
use futures::StreamExt;
use iroh_mdns_address_lookup::DiscoveryEvent;
use std::net::SocketAddr;

pub async fn run(mut events: LanEvents, local: DeviceId, book: SharedBook, dialer: DialerHandle) {
    while let Some(event) = events.next().await {
        match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                let device = DeviceId::from_bytes(*endpoint_info.endpoint_id.as_bytes());
                if device == local {
                    continue;
                }
                let addrs: Vec<SocketAddr> = endpoint_info.data.ip_addrs().copied().collect();
                let name = endpoint_info.data.user_data().map(|data| data.to_string());
                let fresh = book
                    .lock()
                    .expect("address book lock")
                    .observe_lan(device, &addrs, name);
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
