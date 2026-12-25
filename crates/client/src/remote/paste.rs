use anyhow::Context as _;
use gmux_protocol::clipboard::{DELIVERY_TIMEOUT, Destination, ReadEvent};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    time::Instant,
};

#[derive(Default)]
pub(super) struct Pastes {
    serial: Cell<u64>,
    intents: RefCell<HashMap<u64, Intent>>,
}

struct Intent {
    serial: u64,
    destination: Destination,
    epoch: u64,
    expires: Instant,
}

impl Pastes {
    pub fn next(&self) -> anyhow::Result<u64> {
        let serial = self
            .serial
            .get()
            .checked_add(1)
            .context("Paste sequence exhausted")?;
        self.serial.set(serial);
        Ok(serial)
    }

    pub fn remember(
        &self,
        pane: u64,
        serial: u64,
        destination: Destination,
        epoch: u64,
        now: Instant,
    ) {
        let mut intents = self.intents.borrow_mut();
        intents.retain(|_, intent| intent.expires > now);
        if intents.len() >= 16
            && let Some((&pane, _)) = intents.iter().min_by_key(|(_, intent)| intent.expires)
        {
            intents.remove(&pane);
        }
        intents.insert(
            pane,
            Intent {
                serial,
                destination,
                epoch,
                expires: now + DELIVERY_TIMEOUT,
            },
        );
    }

    pub fn revoke(&self, pane: u64) {
        self.intents.borrow_mut().remove(&pane);
    }

    pub fn changed(&self, destination: Destination, epoch: u64) {
        self.intents
            .borrow_mut()
            .retain(|_, intent| intent.destination != destination || intent.epoch == epoch);
    }

    pub fn accept(&self, pane: u64, event: &ReadEvent, now: Instant) -> bool {
        let (destination, epoch, serial) = match event {
            ReadEvent::PasteText {
                destination,
                epoch,
                serial,
            } => (*destination, Some(*epoch), Some(*serial)),
            ReadEvent::Request { request } if request.granted => {
                (request.destination, request.epoch, request.paste_serial)
            }
            _ => return true,
        };
        let mut intents = self.intents.borrow_mut();
        let valid = intents.get(&pane).is_some_and(|intent| {
            intent.destination == destination
                && Some(intent.epoch) == epoch
                && Some(intent.serial) == serial
                && now < intent.expires
        });
        if valid {
            intents.remove(&pane);
        }
        valid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_authority_is_local_scoped_one_use_and_expires() {
        let now = Instant::now();
        let connection = Pastes::default();
        let other_connection = Pastes::default();
        let serial = connection.next().unwrap();
        let event = |destination, epoch, serial| ReadEvent::PasteText {
            serial,
            destination,
            epoch,
        };
        let paste = event(Destination::Clipboard, 3, serial);

        connection.remember(7, serial, Destination::Clipboard, 3, now);
        assert!(!other_connection.accept(7, &paste, now));
        assert!(!connection.accept(8, &paste, now));
        assert!(!connection.accept(7, &event(Destination::Primary, 3, serial), now));
        assert!(!connection.accept(7, &event(Destination::Clipboard, 4, serial), now));
        assert!(!connection.accept(7, &event(Destination::Clipboard, 3, serial + 1), now));
        assert!(connection.accept(7, &paste, now));
        assert!(!connection.accept(7, &paste, now));

        connection.remember(7, serial, Destination::Clipboard, 3, now);
        assert!(!connection.accept(7, &paste, now + DELIVERY_TIMEOUT));
        connection.changed(Destination::Clipboard, 4);
        assert!(!connection.accept(7, &paste, now));
    }
}
