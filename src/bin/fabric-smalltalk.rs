//! smalltalk's fabric plugin: the fabric daemon runs `fabric-smalltalk
//! serve` once per stream to deliver mail from another machine.
fn main() -> std::process::ExitCode {
    smalltalk::cli::fabric_plugin_main()
}
