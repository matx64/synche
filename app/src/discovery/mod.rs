pub mod book;
pub mod dialer;
pub mod lan;
pub mod tailscale;

#[cfg(test)]
mod tests;

pub use book::{AddressBook, Candidate, LanPeer, Source};
pub use dialer::{DialCommand, DialedLink, DialerDeps, DialerHandle};
pub use tailscale::LocalWhois;

use std::sync::{Arc, Mutex};

pub type SharedBook = Arc<Mutex<AddressBook>>;

pub fn shared_book(sync_port: u16) -> SharedBook {
    Arc::new(Mutex::new(AddressBook::new(sync_port)))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaticFeed {
    pub rejected: Vec<String>,
    pub over_cap: Vec<String>,
}

pub fn feed_static(book: &SharedBook, devices: &[crate::config::TrustedDevice]) -> StaticFeed {
    let mut book = book.lock().expect("address book lock");
    let mut feed = StaticFeed::default();
    for device in devices {
        let report = book.set_static(device.id, &device.addresses);
        for text in report.rejected {
            feed.rejected.push(format!("{}: {text}", device.name));
        }
        for text in report.over_cap {
            feed.over_cap.push(format!("{}: {text}", device.name));
        }
    }
    feed
}

pub async fn load_seen(
    book: &SharedBook,
    store: &crate::store::Store,
) -> Result<(), crate::store::StoreError> {
    let rows = store.all_device_seen().await?;
    let mut book = book.lock().expect("address book lock");
    for row in rows {
        book.load_seen(
            row.device,
            row.last_seen_ms,
            row.last_addr.as_deref(),
            row.tailscale_id,
        );
    }
    Ok(())
}
