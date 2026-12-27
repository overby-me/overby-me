//! Work on several targets at the same time: calls whose replies come later, and signals.

use std::collections::BTreeMap;
use std::rc::Rc;

use indexmap::IndexMap;

use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::{Bus, EncodeArgs, Message};
use sd_bus_shared::bus_locator::BUS_SYSUPDATE_MGR;
use sd_daemon_shared::bus_event::{
    BusMatchHandler, BusReplyHandler, BusSlot, bus_add_match_async, bus_attach_event,
    bus_call_method_async,
};
use sd_daemon_shared::daemon::{run, set_signal_exit};
use sd_daemon_shared::{Daemon, application};
use sd_shared::format_table::Table;

use super::{Arguments, SYSUPDATE_TARGET_INTERFACE};

/// How far an update is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// In percent.
    Acquiring(u32),
    Acquired,
    Done,
    /// Without a reason.
    Failed,
    Error(Errno),
}

pub struct Operation {
    pub target_path: String,
    pub target_id: String,

    // The callbacks are gone when these are dropped.
    reply_slot: Option<BusSlot<Client>>,
    pub job_properties_slot: Option<BusSlot<Client>>,
    pub job_finished_slot: Option<BusSlot<Client>>,

    /// The job that is running for an update.
    pub job_id: u64,
    pub job_path: Option<String>,
    /// What the user has asked for, may be empty.
    pub requested_version: String,
}

impl Operation {
    pub fn new(target_path: &str, target_id: &str) -> Self {
        Self {
            target_path: target_path.to_string(),
            target_id: target_id.to_string(),
            reply_slot: None,
            job_properties_slot: None,
            job_finished_slot: None,
            job_id: 0,
            job_path: None,
            requested_version: String::new(),
        }
    }
}

pub struct Client {
    pub daemon: Daemon<Self>,
    pub bus: Bus,
    pub operations: BTreeMap<usize, Operation>,
    /// For calls that take them.
    pub flags: u64,
    pub table: Table,
    /// Of updates, by target and version.
    pub progress: IndexMap<String, Progress>,
}

application!(Client, daemon);

/// Whether an operation goes on after a callback. It does not after an error either, which was logged then.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Finished,
    Continue,
}

pub type ReplyHandler = fn(&mut Client, usize, &Message) -> Result<Next>;

impl Client {
    pub fn new(args: &Arguments, table: Table) -> Result<Self> {
        let mut c = Self {
            daemon: Daemon::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?,
            bus: args.bus()?,
            operations: BTreeMap::new(),
            flags: args.flags(),
            table,
            progress: IndexMap::new(),
        };
        let bus = c.bus.clone();
        bus_attach_event(&mut c, &bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
        set_signal_exit(&mut c)
            .map_err(|e| log_error_errno!(e, "Failed to set up interrupt handler"))?;
        Ok(c)
    }

    pub fn add(&mut self, o: Operation) -> usize {
        let id = self.operations.last_key_value().map_or(0, |(id, _)| id + 1);
        self.operations.insert(id, o);
        id
    }

    /// The last one ends the loop.
    fn finish(&mut self, id: usize) {
        self.operations.remove(&id);
        if self.operations.is_empty() {
            self.daemon.exit(0);
        }
    }

    pub fn operation(&mut self, id: usize) -> Result<&mut Operation> {
        self.operations.get_mut(&id).ok_or(Errno::ENXIO)
    }

    /// Calls a method of the target. There is only one reply to wait for at a time.
    pub fn call<T: EncodeArgs>(
        &mut self,
        id: usize,
        member: &str,
        args: &T,
        handler: ReplyHandler,
    ) -> Result {
        let path = self.operation(id)?.target_path.clone();
        let bus = self.bus.clone();
        let on_reply: BusReplyHandler<Self> = Rc::new(move |c: &mut Self, reply| {
            if handler(c, id, reply) != Ok(Next::Continue) {
                c.finish(id);
            }
        });
        let slot = bus_call_method_async(
            self,
            &bus,
            BUS_SYSUPDATE_MGR.destination,
            &path,
            SYSUPDATE_TARGET_INTERFACE,
            member,
            args,
            on_reply,
        )?;
        self.operation(id)?.reply_slot = Some(slot);
        Ok(())
    }

    /// Subscribes to a signal, as long as the slot exists.
    pub fn match_signal(
        &mut self,
        id: usize,
        path: &str,
        interface: &str,
        member: &str,
        handler: ReplyHandler,
    ) -> Result<BusSlot<Self>> {
        let rule = format!(
            "type='signal',sender='{}',path='{path}',interface='{interface}',member='{member}'",
            BUS_SYSUPDATE_MGR.destination
        );
        let bus = self.bus.clone();
        let on_signal: BusMatchHandler<Self> = Rc::new(move |c: &mut Self, message| {
            if handler(c, id, message) != Ok(Next::Continue) {
                c.finish(id);
            }
            // Others may want to see it.
            false
        });
        bus_add_match_async(self, &bus, &rule, on_signal, None)
    }

    /// `sd_event_loop()`, without what the exit does to the connection.
    pub fn run(&mut self) -> Result {
        // Upstream waits for an interruption if there is nothing to do.
        if self.operations.is_empty() {
            return Ok(());
        }
        while self.daemon.exit_code().is_none() {
            run(self, sd_basic::time::USEC_INFINITY)
                .map_err(|e| log_error_errno!(e, "Failed to start event loop"))?;
        }
        Ok(())
    }
}
