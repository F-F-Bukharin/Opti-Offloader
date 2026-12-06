//! opti-offloader.exe: the windowless agent (no console window at sign-in).
#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(kill_optimizer::agent::main(std::env::args().skip(1).collect()));
}
