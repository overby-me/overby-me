//! A Varlink server in an event loop of its own: `server ADDRESS`. Without an address it serves
//! whoever started it, as with `varlinkctl call ./server ...`.

use sd_basic::json::{Value, json};
use sd_basic::time::now;
use sd_basic::{Errno, Result};
use sd_varlink::idl::{self, FieldType, Interface};
use sd_varlink::json::{self, DispatchField, VariantType};
use sd_varlink::{
    ERROR_EXPECTED_MORE, Link, LinkId, MODE_INVALID, MethodFlags, MethodFn, Server, ServerFlags,
    Source,
};
use std::io::Write;

static INTERFACE: Interface = idl::interface(
    "com.example.Test",
    &[
        idl::interface_comment("What there is to test."),
        idl::method(
            "Greet",
            &[
                idl::input("name", FieldType::String, 0),
                idl::output("greeting", FieldType::String, 0),
            ],
        ),
        idl::method_full(
            "Count",
            idl::REQUIRES_MORE,
            &[
                idl::comment("How far."),
                idl::input("to", FieldType::Int, 0),
                idl::output("n", FieldType::Int, 0),
            ],
        ),
        idl::method("Later", &[idl::output("done", FieldType::Bool, 0)]),
        idl::method("Swap", &[idl::output("fd", FieldType::Int, 0)]),
        idl::method_full("Raw", idl::REQUIRES_UPGRADE, &[]),
        idl::method("Exit", &[]),
        idl::error("NoSuchName", &[idl::field("name", FieldType::String, 0)]),
    ],
);

const METHODS: &[(&str, MethodFn<Manager, ()>)] = &[
    ("com.example.Test.Greet", greet),
    ("com.example.Test.Count", count),
    ("com.example.Test.Later", later),
    ("com.example.Test.Swap", swap),
    ("com.example.Test.Raw", raw),
    ("com.example.Test.Exit", exit),
];

#[derive(Default)]
struct Manager {
    /// Whether we are in event_loop(), and not in loop_auto(), which knows no timers.
    has_timers: bool,
    /// Calls to reply to, and when.
    waiting: Vec<(LinkId, u64)>,
    quit: bool,
}

fn greet(_: &mut Manager, link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        name: Option<String>,
    }
    static TABLE: &[DispatchField<Parameters>] = sd_varlink::dispatch_table! { Parameters;
        "name", VariantType::String, json::dispatch_string, name, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let name = p.name.unwrap_or_default();
    if name == "nobody" {
        return link.error("com.example.Test.NoSuchName", json!({"name": name}));
    }
    link.reply(json!({"greeting": format!("Hello {name}")}))
}

fn count(_: &mut Manager, link: &Link<()>, parameters: &Value, flags: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        to: u32,
    }
    static TABLE: &[DispatchField<Parameters>] = sd_varlink::dispatch_table! { Parameters;
        "to", _, json::dispatch_uint32, to, json::MANDATORY;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, ());
    }
    // Each of them is held back until it is known whether another one follows.
    link.set_sentinel(Some("com.example.Test.NoSuchName"))?;
    for n in 0..p.to {
        link.reply(json!({"n": n}))?;
    }
    Ok(())
}

fn later(m: &mut Manager, link: &Link<()>, _: &Value, _: MethodFlags) -> Result {
    if !m.has_timers {
        return Err(Errno::EOPNOTSUPP);
    }
    m.waiting
        .push((link.defer(), now(libc::CLOCK_MONOTONIC) + 100_000));
    Ok(())
}

fn swap(_: &mut Manager, link: &Link<()>, _: &Value, _: MethodFlags) -> Result {
    let mut theirs = String::new();
    std::io::Read::read_to_string(&mut std::fs::File::from(link.take_fd(0)?), &mut theirs)
        .map_err(|_| Errno::EIO)?;
    let ours = sd_basic::memfd_util::memfd_new_and_seal_string(
        Some("reply"),
        &theirs.chars().rev().collect::<String>(),
    )?;
    let fd = link.push_fd(ours)?;
    link.reply(json!({"fd": fd}))
}

fn raw(_: &mut Manager, link: &Link<()>, _: &Value, _: MethodFlags) -> Result {
    let (input, output) = link.reply_and_upgrade(())?;
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(std::fs::File::from(input)),
        &mut line,
    )
    .map_err(|_| Errno::EIO)?;
    std::fs::File::from(output)
        .write_all(line.to_uppercase().as_bytes())
        .map_err(|_| Errno::EIO)
}

fn exit(m: &mut Manager, link: &Link<()>, _: &Value, _: MethodFlags) -> Result {
    m.quit = true;
    link.reply(())
}

fn event_loop(m: &mut Manager, server: &Server<Manager>) -> Result {
    while !m.quit {
        let now = now(libc::CLOCK_MONOTONIC);
        for (id, _) in m.waiting.extract_if(.., |w| w.1 <= now) {
            if let Some(link) = server.link(id) {
                link.reply(json!({"done": true}))?;
            }
        }

        let items = server.poll_items();
        let mut fds: Vec<libc::pollfd> = items
            .iter()
            .map(|i| libc::pollfd {
                fd: i.fd,
                events: i.events,
                revents: 0,
            })
            .collect();
        let timeout = match m.waiting.iter().map(|w| w.1).min() {
            _ if server.ready() => 0,
            Some(t) => t.saturating_sub(now).div_ceil(1000) as i32,
            None => -1,
        };
        // SAFETY: the array is as long as we say.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
            return Err(Errno::last());
        }

        for (item, fd) in items.iter().zip(&fds).filter(|(_, fd)| fd.revents != 0) {
            match item.source {
                Source::Listen => drop(server.accept(m, item.fd)?),
                Source::Link(id) => drop(server.process(m, id, fd.revents)),
            }
        }
        for id in server.ready_links() {
            server.process(m, id, 0);
        }
    }
    for link in server.links() {
        link.flush()?;
    }
    Ok(())
}

fn main() -> Result {
    let mut m = Manager::default();
    let server = Server::<Manager>::new(
        ServerFlags::ALLOW_FD_PASSING_INPUT
            | ServerFlags::ALLOW_FD_PASSING_OUTPUT
            | ServerFlags::UPGRADABLE
            | ServerFlags::HANDLE_SIGTERM,
    );
    server.set_info("Example", "Test server", "1", "https://example.com/");
    server.add_interface(&INTERFACE)?;
    server.bind_method_many(METHODS)?;

    match std::env::args().nth(1) {
        Some(address) => {
            server.listen_address(&address, MODE_INVALID)?;
            m.has_timers = true;
            event_loop(&mut m, &server)
        }
        None => server.loop_auto(&mut m),
    }
}
