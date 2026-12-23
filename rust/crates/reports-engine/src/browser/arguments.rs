use std::path::Path;

use crate::{BrowserOptions, BrowserTransport};

const DISABLED_FEATURES: &str = "--disable-features=";

/// Builds the browser's command line. Extra arguments can override ordinary switches; those that
/// restrict networking come last, so nothing overrides them.
pub(super) fn build(
    options: &BrowserOptions,
    profile_directory: &Path,
    restrict_network: bool,
) -> Vec<String> {
    let mut arguments: Vec<String> = [
        match options.transport {
            BrowserTransport::WebSocket => "--remote-debugging-port=0",
            BrowserTransport::Pipe => "--remote-debugging-pipe",
        },
        &format!("--user-data-dir={}", profile_directory.display()),
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-gpu",
        // WebGL by the processor, which Chrome did unasked until version 158. It is "unsafe" because generated code then
        // runs in the GPU process. That has a sandbox of its own, and is how it always was here. Extra arguments can take
        // WebGL away.
        "--enable-unsafe-swiftshader",
        "--hide-scrollbars",
        "--mute-audio",
        // Nobody scrolls. Like this, a page has loaded once its lazy images and frames have.
        // And nobody looks: without compositing, frames still run callbacks, observers, and transitions, but
        // nothing is painted into layers. That saves a scripted document about a sixth of its CPU time, and
        // WebGL canvases are in the PDF, which are empty otherwise. Chrome ignores a setting it does not know,
        // so the conformance suite prints such a canvas.
        "--blink-settings=lazyLoadEnabled=false,acceleratedCompositingEnabled=false",
        "--disable-background-networking",
        "--disable-background-timer-throttling",
        "--disable-backgrounding-occluded-windows",
        "--disable-renderer-backgrounding",
        "--disable-breakpad",
        "--disable-crash-reporter",
        "--disable-client-side-phishing-detection",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-extensions",
        "--disable-hang-monitor",
        "--disable-ipc-flooding-protection",
        "--disable-prompt-on-repost",
        "--disable-sync",
        "--metrics-recording-only",
        "--password-store=basic",
        "--use-mock-keychain",
    ]
    .map(str::to_owned)
    .into();

    for (enabled, switch) in [
        (options.headless, "--headless"),
        (options.no_sandbox, "--no-sandbox"),
        (options.disable_dev_shm_usage, "--disable-dev-shm-usage"),
    ] {
        if enabled {
            arguments.push(switch.to_owned());
        }
    }
    let (disabled, others): (Vec<_>, Vec<_>) = options
        .extra_arguments
        .iter()
        .partition(|argument| argument.starts_with(DISABLED_FEATURES));
    arguments.extend(others.into_iter().cloned());
    // Chromium takes only the last of these switches.
    let mut disabled: Vec<_> = disabled
        .iter()
        .filter_map(|argument| argument.strip_prefix(DISABLED_FEATURES))
        .collect();
    if restrict_network {
        // It announces a name for each address by multicast as soon as a document makes a peer connection.
        // Without it a document could learn the address, but the policy below leaves it none to learn.
        disabled.push("WebRtcHideLocalIpsWithMdns");
    }
    if !disabled.is_empty() {
        arguments.push(format!("{DISABLED_FEATURES}{}", disabled.join(",")));
    }

    if restrict_network {
        // HTTP and WebSocket traffic goes to the context's deny proxy. Close the common UDP and
        // direct DNS routes around it too.
        arguments.extend(
            [
                "--disable-quic",
                "--dns-prefetch-disable",
                "--host-resolver-rules=MAP * ~NOTFOUND",
                // The first is chrome-headless-shell's, the second Chrome's.
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--webrtc-ip-handling-policy=disable_non_proxied_udp",
            ]
            .map(str::to_owned),
        );
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(options: &BrowserOptions, restrict: bool) -> Vec<String> {
        build(options, Path::new("/tmp/my profile"), restrict)
    }

    fn has(arguments: &[String], argument: &str) -> bool {
        arguments.iter().any(|known| known == argument)
    }

    #[test]
    fn defaults_run_headless_with_the_sandbox_and_shared_memory() {
        let arguments = arguments(&BrowserOptions::default(), false);
        assert!(has(&arguments, "--headless"));
        assert!(has(&arguments, "--remote-debugging-pipe"));
        assert!(has(&arguments, "--enable-unsafe-swiftshader"));
        assert!(!arguments.iter().any(|known| known.contains("-port")));
        assert!(has(&arguments, "--user-data-dir=/tmp/my profile"));
        assert!(!has(&arguments, "--no-sandbox"));
        assert!(!has(&arguments, "--disable-dev-shm-usage"));
        assert!(!has(&arguments, "--disable-quic"));
    }

    #[test]
    fn a_web_socket_needs_a_port() {
        let options = BrowserOptions {
            transport: BrowserTransport::WebSocket,
            ..BrowserOptions::default()
        };
        let arguments = arguments(&options, true);
        assert!(has(&arguments, "--remote-debugging-port=0"));
        assert!(!has(&arguments, "--remote-debugging-pipe"));
    }

    #[test]
    fn options_map_to_switches_and_extra_arguments_come_last() {
        let options = BrowserOptions {
            headless: false,
            no_sandbox: true,
            disable_dev_shm_usage: true,
            extra_arguments: vec!["--lang=es".to_owned()],
            ..BrowserOptions::default()
        };
        let arguments = arguments(&options, false);
        assert!(!has(&arguments, "--headless"));
        assert!(has(&arguments, "--no-sandbox"));
        assert!(has(&arguments, "--disable-dev-shm-usage"));
        assert_eq!(arguments.last().unwrap(), "--lang=es");
    }

    #[test]
    fn features_disabled_by_configuration_and_by_the_engine_share_one_switch() {
        let disabled = |extra: &[&str], restrict| {
            let options = BrowserOptions {
                extra_arguments: extra
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect(),
                ..BrowserOptions::default()
            };
            let mut arguments = arguments(&options, restrict);
            arguments.retain(|argument| argument.starts_with(DISABLED_FEATURES));
            arguments
        };
        let extra = [
            "--disable-features=A,B",
            "--lang=es",
            "--disable-features=C",
        ];
        assert_eq!(disabled(&extra, false), ["--disable-features=A,B,C"]);
        assert_eq!(
            disabled(&extra, true),
            ["--disable-features=A,B,C,WebRtcHideLocalIpsWithMdns"]
        );
        assert_eq!(
            disabled(&[], true),
            ["--disable-features=WebRtcHideLocalIpsWithMdns"]
        );
        assert_eq!(disabled(&[], false), [""; 0]);
    }

    #[test]
    fn restricted_networking_cannot_be_overridden_by_extra_arguments() {
        let options = BrowserOptions {
            extra_arguments: vec!["--host-resolver-rules=".to_owned()],
            ..BrowserOptions::default()
        };
        let arguments = arguments(&options, true);
        assert_eq!(
            arguments[arguments.len() - 5..],
            [
                "--disable-quic",
                "--dns-prefetch-disable",
                "--host-resolver-rules=MAP * ~NOTFOUND",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--webrtc-ip-handling-policy=disable_non_proxied_udp",
            ]
        );
    }
}
