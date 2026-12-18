use std::io;
use std::process::ExitCode;

use clap::Parser;
use dit_conformance::{Cli, execute};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let code = execute(cli, &mut stdout, &mut stderr);
    ExitCode::from(code as u8)
}
