use std::path::Path;
use std::sync::Once;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                *s
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.as_str()
            } else {
                "<non-string panic payload>"
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown location>".to_string());
            tracing::error!(location = %location, payload = %payload, "Unhandled panic in pris-daemon");
            prev(info);
        }));
    });
}

pub fn init_logging(logs_dir: &Path) -> Option<WorkerGuard> {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,pris_daemon=debug,pris_media=debug"));

    let fmt_stderr = tracing_subscriber::fmt::layer().with_target(false);

    match std::fs::create_dir_all(logs_dir) {
        Ok(()) => {
            let file_appender = tracing_appender::rolling::daily(logs_dir, "pris-daemon.log");
            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

            let fmt_file = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(non_blocking);

            let init_res = tracing_subscriber::registry()
                .with(env_filter)
                .with(fmt_stderr)
                .with(fmt_file)
                .try_init();

            if init_res.is_ok() {
                install_panic_hook();
                Some(guard)
            } else {
                None
            }
        }
        Err(err) => {
            eprintln!(
                "pris-daemon: failed to create logs dir {}: {err}; falling back to stderr logging",
                logs_dir.display()
            );
            if tracing_subscriber::registry()
                .with(env_filter)
                .with(fmt_stderr)
                .try_init()
                .is_ok()
            {
                install_panic_hook();
            }
            None
        }
    }
}
