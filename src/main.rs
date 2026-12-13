use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;

use roca_playground::cli::{Build, CliHooks, execute};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    #[cfg(unix)]
    let hooks = CliHooks {
        in_fd: Some(stdin.as_raw_fd()),
        out_fd: Some(stdout.as_raw_fd()),
        err_fd: Some(stderr.as_raw_fd()),
        ..Default::default()
    };
    #[cfg(not(unix))]
    let hooks = CliHooks::default();
    let (code, res) = execute(
        Build {
            version: option_env!("ROCA_PLAYGROUND_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_string(),
            commit: option_env!("ROCA_PLAYGROUND_COMMIT")
                .unwrap_or("")
                .to_string(),
        },
        &args,
        &mut stdin,
        &mut stdout,
        &mut stderr,
        hooks,
    );
    if let Err(err) = res {
        eprintln!("{err}");
    }
    std::process::exit(code);
}
