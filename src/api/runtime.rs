//! Vendored from upstream `rust/src/lib.rs`: the tokio `RUNTIME` and
//! `init_logger` that the api subset (`do_first_time_init`, internal spawns)
//! depends on. The Android branch is dropped — this is a desktop client.
//!
//! Note: the crate already has `crate::runtime` (the tokio runtime backing the
//! GTK bridge). This second runtime mirrors upstream so the vendored api code
//! is a faithful copy; you can later unify the two if you like.

use std::path::Path;
use std::sync::LazyLock;

use flexi_logger::{opt_format, Age, Cleanup, Criterion, FileSpec, Logger, Naming, WriteMode};
use log::info;

#[allow(dead_code)]
pub static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    info!("creating runner");
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("tokio-rustpush")
        .enable_all()
        .build()
        .unwrap()
});

/// What is logged: ours at debug, the rest from warnings on. The vendored
/// Apple crates write sign-in tokens, phone numbers and message content below
/// that, and `imessage::messages` outgoing messages even as warnings. People
/// share logs when something is wrong, so none of it may be in there.
const LOG_SPEC: &str = "warn, bubbles=debug, rustpush::imessage::messages=error";

pub fn init_logger(path: &Path) {
    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", LOG_SPEC);
    }
    let system = pretty_env_logger::formatted_builder().build();

    let (logger, _) = Logger::try_with_str(LOG_SPEC)
        .expect("No logger?")
        .log_to_file(
            FileSpec::default()
                .directory(path.join("logs"))
                .suppress_timestamp(),
        )
        .append()
        .format(opt_format)
        .cleanup_in_background_thread(false)
        .rotate(
            Criterion::AgeOrSize(Age::Day, 1024 * 1024 * 10 /* 10 MB */),
            Naming::Numbers,
            Cleanup::KeepLogFiles(1),
        )
        .write_mode(WriteMode::BufferAndFlush)
        .build()
        .unwrap();

    multi_log::MultiLogger::init(vec![Box::new(system), logger], log::Level::Trace)
        .expect("No init?");
}

#[cfg(test)]
mod tests {
    use super::LOG_SPEC;
    use flexi_logger::LogSpecification;
    use log::Level;

    #[test]
    fn nothing_personal_is_logged_by_the_apple_crates() {
        let spec = LogSpecification::parse(LOG_SPEC).expect("spec parses");
        for module in ["rustpush::auth", "rustpush::aps", "rustpush::imessage::aps_client", "icloud_auth::client"] {
            assert!(!spec.enabled(Level::Info, module), "{module}");
            assert!(spec.enabled(Level::Warn, module), "{module}");
        }
        assert!(!spec.enabled(Level::Warn, "rustpush::imessage::messages"));
        assert!(spec.enabled(Level::Error, "rustpush::imessage::messages"));
        assert!(spec.enabled(Level::Debug, "bubbles::protocol::rustpush_backend"));
    }
}
