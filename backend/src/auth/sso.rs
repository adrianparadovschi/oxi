use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A single-use SSO ticket holding the mailbox credentials needed to
/// provision an oxi session when the visitor's browser redeems it.
///
/// Tickets live in process memory only, expire after [`TicketStore::TTL`]
/// and are removed on first use, so a leaked ticket URL cannot be replayed.
#[derive(Clone)]
pub struct SsoTicket {
    pub email: String,
    pub password: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls: bool,
    pub expires_at: Instant,
}

/// In-memory store of outstanding SSO tickets.
#[derive(Default)]
pub struct TicketStore {
    inner: Mutex<HashMap<String, SsoTicket>>,
}

impl TicketStore {
    /// How long a ticket stays redeemable after creation.
    pub const TTL: Duration = Duration::from_secs(60);

    pub fn insert(&self, ticket: String, entry: SsoTicket) {
        let now = Instant::now();
        let mut map = self.inner.lock().expect("ticket store poisoned");
        map.retain(|_, t| t.expires_at > now);
        map.insert(ticket, entry);
    }

    /// Redeem a ticket. Returns the entry only when it exists and has not
    /// expired; the ticket is removed either way (single use).
    pub fn consume(&self, ticket: &str) -> Option<SsoTicket> {
        let now = Instant::now();
        let mut map = self.inner.lock().expect("ticket store poisoned");
        let entry = map.remove(ticket)?;
        if entry.expires_at <= now {
            None
        } else {
            Some(entry)
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("ticket store poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ttl: Duration) -> SsoTicket {
        SsoTicket {
            email: "lt.arh@idgrup.ro".to_string(),
            password: "secret".to_string(),
            imap_host: "m.idgrup.ro".to_string(),
            imap_port: 143,
            imap_tls: false,
            smtp_host: "m.idgrup.ro".to_string(),
            smtp_port: 587,
            smtp_tls: true,
            expires_at: Instant::now() + ttl,
        }
    }

    #[test]
    fn insert_then_consume_returns_entry() {
        let store = TicketStore::default();
        store.insert("t1".to_string(), entry(TicketStore::TTL));
        let got = store.consume("t1");
        assert!(got.is_some());
        assert_eq!(got.unwrap().email, "lt.arh@idgrup.ro");
    }

    #[test]
    fn consume_is_single_use() {
        let store = TicketStore::default();
        store.insert("t1".to_string(), entry(TicketStore::TTL));
        assert!(store.consume("t1").is_some());
        assert!(store.consume("t1").is_none());
    }

    #[test]
    fn expired_ticket_is_rejected_and_removed() {
        let store = TicketStore::default();
        store.insert("t1".to_string(), entry(Duration::ZERO));
        assert!(store.consume("t1").is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn unknown_ticket_is_none() {
        let store = TicketStore::default();
        assert!(store.consume("nope").is_none());
    }
}
