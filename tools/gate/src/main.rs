use std::process::ExitCode;

fn main() -> ExitCode {
    let code = neubox_sqlite_gate::cli_main(std::env::args_os().skip(1));
    ExitCode::from(code as u8)
}
