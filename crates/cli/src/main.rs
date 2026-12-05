fn main() -> std::process::ExitCode {
    // SAFETY: Still single-threaded; Extensions::default only registers factories.
    unsafe { bruh_cli::run(bruh_cli::Extensions::default()) }
}
