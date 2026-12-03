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

pub fn feed_static(book: &SharedBook, devices: &[crate::config::TrustedDevice]) -> Vec<String> {
    let mut book = book.lock().expect("address book lock");
    let mut rejected = Vec::new();
    for device in devices {
        for text in book.set_static(device.id, &device.addresses) {
            rejected.push(format!("{}: {text}", device.name));
        }
    }
    rejected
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
