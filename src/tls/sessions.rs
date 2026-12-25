//! What a client keeps to resume TLS sessions.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustls::NamedGroup;
use rustls::client::{ClientSessionStore, Tls12ClientSessionValue, Tls13ClientSessionValue};
use rustls::pki_types::ServerName;

use crate::limits::{TLS_SERVERS_REMEMBERED, TLS_TICKETS_PER_SERVER};

/// Remembers the servers a client met, in the order it met them. It does what rustls's own store
/// does, which takes room for all the servers it may ever remember at the start.
#[derive(Default)]
pub struct Sessions(Mutex<VecDeque<Server>>);

struct Server {
    name: ServerName<'static>,
    group: Option<NamedGroup>,
    tls12: Option<Tls12ClientSessionValue>,
    /// Each resumes 1 session. The oldest is first, the newest goes out first.
    tickets: VecDeque<Tls13ClientSessionValue>,
}

impl Sessions {
    fn servers(&self) -> MutexGuard<'_, VecDeque<Server>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read<T>(
        &self,
        name: &ServerName<'_>,
        read: impl FnOnce(&mut Server) -> Option<T>,
    ) -> Option<T> {
        (self.servers().iter_mut())
            .find(|server| server.name == *name)
            .and_then(read)
    }

    /// Changes what is kept of a server. A new one takes the place of the oldest.
    fn edit(&self, name: ServerName<'static>, edit: impl FnOnce(&mut Server)) {
        let mut servers = self.servers();
        if let Some(server) = servers.iter_mut().find(|server| server.name == name) {
            return edit(server);
        }
        if servers.len() == TLS_SERVERS_REMEMBERED {
            servers.pop_front();
        }
        let mut server = Server {
            name,
            group: None,
            tls12: None,
            tickets: VecDeque::new(),
        };
        edit(&mut server);
        servers.push_back(server);
    }
}

impl ClientSessionStore for Sessions {
    fn set_kx_hint(&self, name: ServerName<'static>, group: NamedGroup) {
        self.edit(name, |server| server.group = Some(group));
    }

    fn kx_hint(&self, name: &ServerName<'_>) -> Option<NamedGroup> {
        self.read(name, |server| server.group)
    }

    fn set_tls12_session(&self, name: ServerName<'static>, session: Tls12ClientSessionValue) {
        self.edit(name, |server| server.tls12 = Some(session));
    }

    fn tls12_session(&self, name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.read(name, |server| server.tls12.clone())
    }

    fn remove_tls12_session(&self, name: &ServerName<'static>) {
        self.read(name, |server| server.tls12.take());
    }

    fn insert_tls13_ticket(&self, name: ServerName<'static>, ticket: Tls13ClientSessionValue) {
        self.edit(name, |server| {
            if server.tickets.len() == TLS_TICKETS_PER_SERVER {
                server.tickets.pop_front();
            }
            server.tickets.push_back(ticket);
        });
    }

    fn take_tls13_ticket(&self, name: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
        self.read(name, |server| server.tickets.pop_back())
    }
}

/// Shows nothing, since the sessions are secret.
impl fmt::Debug for Sessions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sessions").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_past_the_limit_takes_the_place_of_the_oldest() {
        let sessions = Sessions::default();
        let name = |at: usize| ServerName::try_from(format!("server{at}.test")).unwrap();
        for at in 0..=TLS_SERVERS_REMEMBERED {
            sessions.set_kx_hint(name(at), NamedGroup::X25519);
            sessions.set_kx_hint(name(0), NamedGroup::secp256r1);
        }
        let known = |at: &usize| sessions.kx_hint(&name(*at)).is_some();
        // The last one pushed out server 0, which came back and pushed out server 1.
        assert_eq!((0..=TLS_SERVERS_REMEMBERED).find(|at| !known(at)), Some(1));
        assert_eq!(sessions.kx_hint(&name(0)), Some(NamedGroup::secp256r1));
    }
}
