//! Keeping track of clients (bus-track.c): a set of names that shrinks when their owners go away.

use crate::bus_internal::service_name_is_valid;
use crate::bus_match::MatchRule;
use crate::bus_message::Message;
use crate::error::BusResult;
use crate::sd_bus::Bus;
use indexmap::IndexMap;
use sd_basic::{Errno, Result, log_debug_errno_field};

struct Item {
    n_ref: u32,
    rule: MatchRule,
    /// The reply to AddMatch is still outstanding.
    install_cookie: Option<u64>,
}

/// Feed it all messages of the connection with `process()`, which tells when the last name is gone.
pub struct Track {
    bus: Bus,
    recursive: bool,
    names: IndexMap<String, Item>,
}

impl Track {
    /// EINVAL for a connection without a bus: there the end of the connection is all there is to
    /// watch.
    pub fn new(bus: &Bus) -> Result<Self> {
        if !bus.is_bus_client() {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            bus: bus.clone(),
            recursive: false,
            names: IndexMap::new(),
        })
    }

    pub fn bus(&self) -> &Bus {
        &self.bus
    }

    /// Whether names are counted, so that they have to be removed as often as they were added.
    pub fn set_recursive(&mut self, b: bool) -> Result {
        if self.recursive != b && !self.names.is_empty() {
            return Err(Errno::EBUSY);
        }
        self.recursive = b;
        Ok(())
    }

    /// Blocks to find out whether the name exists at all, the error is NameHasNoOwner if it does not.
    pub fn add_name(&mut self, name: &str) -> BusResult {
        if !service_name_is_valid(name) {
            return Err(Errno::EINVAL.into());
        }
        if let Some(i) = self.names.get_mut(name) {
            if self.recursive {
                // Clients can ask for this as often as they like.
                i.n_ref = i.n_ref.checked_add(1).ok_or(Errno::EOVERFLOW)?;
            }
            return Ok(());
        }

        // First watch it, then check whether it is there: it may go away in between.
        let rule = MatchRule::parse(&format!(
            "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',\
             interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
        ))?;
        let install_cookie = self.bus.add_match_async(&rule.to_string())?;
        if let Err(e) = self.bus.get_name_owner(name) {
            let _ = self.bus.remove_match(&rule.to_string());
            return Err(e);
        }
        self.names.insert(
            name.into(),
            Item {
                n_ref: 1,
                rule,
                install_cookie,
            },
        );
        Ok(())
    }

    /// Returns whether it was there.
    pub fn remove_name(&mut self, name: &str) -> bool {
        let Some(i) = self.names.get_mut(name) else {
            return false;
        };
        i.n_ref -= 1;
        if i.n_ref == 0 {
            self.remove_name_fully(name);
        }
        true
    }

    fn remove_name_fully(&mut self, name: &str) {
        if let Some(i) = self.names.shift_remove(name) {
            let _ = self.bus.remove_match(&i.rule.to_string());
        }
    }

    /// EINVAL if the message came over another connection.
    fn sender<'a>(&self, m: &'a Message) -> Result<&'a str> {
        if m.bus().as_ref() != Some(&self.bus) {
            return Err(Errno::EINVAL);
        }
        m.sender().ok_or(Errno::EINVAL)
    }

    pub fn add_sender(&mut self, m: &Message) -> BusResult {
        self.add_name(self.sender(m)?)
    }

    pub fn remove_sender(&mut self, m: &Message) -> Result<bool> {
        Ok(self.remove_name(self.sender(m)?))
    }

    /// How many names there are, no matter how often each.
    pub fn count(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    pub fn count_name(&self, name: &str) -> u32 {
        self.names.get(name).map_or(0, |i| i.n_ref)
    }

    pub fn count_sender(&self, m: &Message) -> Result<u32> {
        Ok(self.count_name(self.sender(m)?))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.keys().map(String::as_str)
    }

    /// `bus_track_to_strv()`: each name as often as it was added, for passing them on.
    pub fn to_strv(&self) -> Vec<String> {
        self.names
            .iter()
            .flat_map(|(n, i)| std::iter::repeat_n(n.clone(), i.n_ref as usize))
            .collect()
    }

    /// Looks at a message for whether somebody left. True if that was the last one.
    pub fn process(&mut self, m: &Message) -> bool {
        if self.names.is_empty() || m.bus().is_some_and(|b| b != self.bus) {
            return false;
        }

        if m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected")) {
            self.names.clear();
            return true;
        }

        if m.reply_cookie() != 0 {
            let cookie = Some(m.reply_cookie());
            let Some((name, i)) = self
                .names
                .iter_mut()
                .find(|(_, i)| i.install_cookie == cookie)
            else {
                return false;
            };
            i.install_cookie = None;
            let Some(e) = m.error() else {
                return false;
            };
            log_debug_errno_field!(e, "Failed to install match for tracking name '{name}': {e}");
            let name = name.clone();
            self.names.shift_remove(&name);
            return self.names.is_empty();
        }

        // Names are unique ones, so with a new owner it is not who we knew.
        let name = m.get_arg(0).ok().map(str::to_owned);
        let _ = m.rewind(true);
        let Some(name) = name else {
            return false;
        };
        if !self.names.get(&name).is_some_and(|i| i.rule.matches(m)) {
            return false;
        }
        self.remove_name_fully(&name);
        self.names.is_empty()
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        for i in self.names.values() {
            let _ = self.bus.remove_match(&i.rule.to_string());
        }
    }
}
