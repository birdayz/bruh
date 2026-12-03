// Compatibility entrypoint for older installations and frozen remote_command
// values. The supported user command is `bruh sandbox`.
fn main() {
    bruh_sandbox_cli::entry(std::env::args_os().skip(1));
}
