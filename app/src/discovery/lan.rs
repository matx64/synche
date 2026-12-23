use super::SharedBook;
use super::dialer::DialerHandle;
use crate::model::DeviceId;
use crate::net::lan::{LanEvent, LanEvents};
use crate::util::sync::MutexExt;

pub async fn run(mut events: LanEvents, local: DeviceId, book: SharedBook, dialer: DialerHandle) {
    while let Some(event) = events.recv().await {
        match event {
            LanEvent::Seen {
                device,
                addrs,
                name,
            } => {
                if device == local {
                    continue;
                }
                let fresh = book.locked().observe_lan(device, &addrs, name);
                if fresh {
                    dialer.wake(device);
                }
            }
            LanEvent::Gone { device } => book.locked().expire_lan(&device),
        }
    }
}
