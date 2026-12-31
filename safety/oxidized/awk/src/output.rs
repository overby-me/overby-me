//! Standard output, written in large pieces unless somebody looks at it. Everything that starts another program or ends this one
//! has to `flush` before.

use std::cell::RefCell;
use std::io::{self, BufWriter, IsTerminal, Stdout, Write};
use std::process;

thread_local! {
    static OUTPUT: RefCell<BufWriter<Stdout>> = RefCell::new(BufWriter::with_capacity(1 << 16, io::stdout()));
}

pub fn write(bytes: &[u8]) {
    let result = OUTPUT.with_borrow_mut(|output| {
        output.write_all(bytes)?;
        if output.get_ref().is_terminal() {
            output.flush()?;
        }
        Ok(())
    });
    check(result);
}

pub fn flush() {
    check(OUTPUT.with_borrow_mut(Write::flush));
}

pub fn exit(status: i32) -> ! {
    flush();
    process::exit(status)
}

fn check(result: io::Result<()>) {
    let Err(e) = result else {
        return;
    };
    // Others die of a signal if nobody reads any more.
    if e.kind() == io::ErrorKind::BrokenPipe {
        process::exit(128 + 13);
    }
    eprintln!("awk: fatal: cannot write to standard output: {e}");
    process::exit(2);
}
