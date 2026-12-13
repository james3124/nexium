//! Single-source registry of the CDP commands Nexium actually dispatches.
//!
//! `/json/protocol` (`cdp::protocol`) and `Schema.getDomains` are both
//! generated from this table, so advertised == implemented: only entries
//! with [`CommandStatus::Implemented`] and [`EntryKind::Command`] are
//! advertised. Dispatch in `cdp.rs` itself is unchanged — a [`Stub`] entry
//! still returns its current `{}`/empty result for compatibility, and an
//! [`Unsupported`] entry still returns `-32601`, but neither is advertised.
//! When a command becomes real, flip its status here and it appears in
//! both protocol surfaces automatically.
//!
//! Honesty notes on entries still marked [`CommandStatus::Implemented`]:
//! several are simplified shims rather than the full CDP semantics, to be
//! completed by later phases of `docs/V8_CDP_PLAN.md` —
//! `Target.attachToTarget` echoes the socket target as the `sessionId`
//! (no flattened-session routing yet, Phase 4), `DOM.resolveNode` mints
//! `node-<id>` object IDs consumed by the `Runtime.callFunctionOn` selector
//! shim (real Runtime object IDs are Phase 5), `Page.getFrameTree` and
//! `Page.getNavigationHistory` describe a single synthetic frame/entry,
//! `Page.setCookie` only honours the `cookies` array shape, and
//! `Page.deleteCookie` deletes all cookies for the target.

/// Whether a dispatched command really does what CDP promises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandStatus {
    /// Dispatch performs the operation (or returns real data) via `ApiService`.
    Implemented,
    /// Dispatch accepts the method but returns a canned `{}`/empty/zero
    /// result with no (or only incidental) effect. Preserved for wire
    /// compatibility; not advertised.
    Stub,
    /// Dispatch explicitly rejects the method with `-32601`. Not advertised.
    Unsupported,
}

/// Whether a registry entry is a client-invoked command or a server event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Command,
    Event,
}

/// One CDP command or event: `<domain>.<name>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdpEntry {
    pub domain: &'static str,
    pub name: &'static str,
    pub status: CommandStatus,
    pub kind: EntryKind,
}

impl CdpEntry {
    /// Full CDP method name, e.g. `Runtime.evaluate`.
    pub fn method(self) -> String {
        format!("{}.{}", self.domain, self.name)
    }

    /// Only genuinely implemented commands are advertised in
    /// `/json/protocol` and `Schema.getDomains`.
    pub fn is_advertised(self) -> bool {
        self.kind == EntryKind::Command && self.status == CommandStatus::Implemented
    }
}

const fn command(domain: &'static str, name: &'static str, status: CommandStatus) -> CdpEntry {
    CdpEntry {
        domain,
        name,
        status,
        kind: EntryKind::Command,
    }
}

const fn event(domain: &'static str, name: &'static str) -> CdpEntry {
    CdpEntry {
        domain,
        name,
        status: CommandStatus::Implemented,
        kind: EntryKind::Event,
    }
}

/// Every CDP command with a dispatch arm in `cdp.rs` today, grouped by
/// domain. Stub and unsupported entries are listed so the registry stays a
/// complete inventory of dispatch behaviour, not just of the advertised
/// subset.
pub const COMMANDS: &[CdpEntry] = &[
    // Browser
    command("Browser", "getVersion", CommandStatus::Implemented),
    command("Browser", "getBrowserCommandLine", CommandStatus::Stub),
    command("Browser", "close", CommandStatus::Stub),
    // Target
    command("Target", "getTargets", CommandStatus::Implemented),
    command("Target", "getTargetInfo", CommandStatus::Implemented),
    command("Target", "createTarget", CommandStatus::Implemented),
    command("Target", "closeTarget", CommandStatus::Implemented),
    command("Target", "attachToTarget", CommandStatus::Implemented),
    command("Target", "activateTarget", CommandStatus::Stub),
    command("Target", "setDiscoverTargets", CommandStatus::Stub),
    command("Target", "setAutoAttach", CommandStatus::Stub),
    command("Target", "detachFromTarget", CommandStatus::Stub),
    // Page
    command("Page", "enable", CommandStatus::Stub),
    command("Page", "disable", CommandStatus::Stub),
    command("Page", "navigate", CommandStatus::Implemented),
    command("Page", "reload", CommandStatus::Implemented),
    command("Page", "captureScreenshot", CommandStatus::Implemented),
    command("Page", "getLayoutMetrics", CommandStatus::Implemented),
    command("Page", "getFrameTree", CommandStatus::Implemented),
    command("Page", "getNavigationHistory", CommandStatus::Implemented),
    command("Page", "getCookies", CommandStatus::Implemented),
    command("Page", "setCookie", CommandStatus::Implemented),
    command("Page", "deleteCookie", CommandStatus::Implemented),
    command("Page", "bringToFront", CommandStatus::Stub),
    command("Page", "close", CommandStatus::Implemented),
    command("Page", "setLifecycleEventsEnabled", CommandStatus::Stub),
    // Runtime
    command("Runtime", "enable", CommandStatus::Stub),
    command("Runtime", "disable", CommandStatus::Stub),
    command("Runtime", "evaluate", CommandStatus::Implemented),
    command("Runtime", "callFunctionOn", CommandStatus::Implemented),
    command("Runtime", "getProperties", CommandStatus::Stub),
    command("Runtime", "releaseObject", CommandStatus::Stub),
    // DOM
    command("DOM", "enable", CommandStatus::Stub),
    command("DOM", "disable", CommandStatus::Stub),
    command("DOM", "getDocument", CommandStatus::Implemented),
    command("DOM", "describeNode", CommandStatus::Implemented),
    command("DOM", "querySelector", CommandStatus::Implemented),
    command("DOM", "querySelectorAll", CommandStatus::Implemented),
    command("DOM", "getOuterHTML", CommandStatus::Implemented),
    command("DOM", "getAttributes", CommandStatus::Implemented),
    command("DOM", "getBoxModel", CommandStatus::Implemented),
    command("DOM", "getContentQuads", CommandStatus::Implemented),
    command("DOM", "getNodeForLocation", CommandStatus::Implemented),
    command("DOM", "resolveNode", CommandStatus::Implemented),
    command("DOM", "focus", CommandStatus::Implemented),
    command("DOM", "scrollIntoViewIfNeeded", CommandStatus::Implemented),
    // Input
    command("Input", "dispatchMouseEvent", CommandStatus::Implemented),
    command("Input", "dispatchKeyEvent", CommandStatus::Implemented),
    command("Input", "insertText", CommandStatus::Implemented),
    // Network
    command("Network", "enable", CommandStatus::Stub),
    command("Network", "setCacheDisabled", CommandStatus::Implemented),
    command("Network", "clearBrowserCache", CommandStatus::Implemented),
    command("Network", "setExtraHTTPHeaders", CommandStatus::Unsupported),
    command(
        "Network",
        "emulateNetworkConditions",
        CommandStatus::Unsupported,
    ),
    // Storage
    command("Storage", "getCookies", CommandStatus::Implemented),
    command("Storage", "setCookies", CommandStatus::Implemented),
    command("Storage", "clearDataForOrigin", CommandStatus::Implemented),
    command("Storage", "getUsageAndQuota", CommandStatus::Stub),
    // Log
    command("Log", "enable", CommandStatus::Stub),
    // Console
    command("Console", "enable", CommandStatus::Stub),
    // Performance
    command("Performance", "enable", CommandStatus::Stub),
    command("Performance", "disable", CommandStatus::Stub),
    command("Performance", "getMetrics", CommandStatus::Stub),
    // Security
    command("Security", "enable", CommandStatus::Stub),
    command("Security", "disable", CommandStatus::Stub),
    command(
        "Security",
        "setIgnoreCertificateErrors",
        CommandStatus::Unsupported,
    ),
    // Emulation
    command(
        "Emulation",
        "setDeviceMetricsOverride",
        CommandStatus::Implemented,
    ),
    command(
        "Emulation",
        "clearDeviceMetricsOverride",
        CommandStatus::Implemented,
    ),
    // Schema
    command("Schema", "getDomains", CommandStatus::Implemented),
    // Fetch
    command("Fetch", "enable", CommandStatus::Unsupported),
    command("Fetch", "disable", CommandStatus::Unsupported),
];

/// Events already emitted by `cdp.rs` (after `Page.navigate`, regardless of
/// any `*.enable` stub). Listed for completeness; events are never
/// advertised as commands.
pub const EVENTS: &[CdpEntry] = &[
    event("Page", "domContentEventFired"),
    event("Page", "loadEventFired"),
    event("Network", "requestWillBeSent"),
    event("Network", "responseReceived"),
    event("Network", "loadingFinished"),
    event("Runtime", "consoleAPICalled"),
    event("Log", "entryAdded"),
];

/// Domains with at least one advertised command, in registry order.
/// Both `/json/protocol` and `Schema.getDomains` use this list, so the
/// two surfaces can never drift apart.
pub fn advertised_domains() -> Vec<&'static str> {
    let mut domains: Vec<&'static str> = Vec::new();
    for entry in COMMANDS.iter().filter(|entry| entry.is_advertised()) {
        if !domains.contains(&entry.domain) {
            domains.push(entry.domain);
        }
    }
    domains
}

/// Advertised command names for one domain, in registry order.
pub fn advertised_command_names(domain: &str) -> Vec<&'static str> {
    COMMANDS
        .iter()
        .filter(|entry| entry.is_advertised() && entry.domain == domain)
        .map(|entry| entry.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// `dispatch` in `cdp.rs` matches on string literals; every registry
    /// command (and every emitted event) must appear there verbatim.
    const CDP_SOURCE: &str = include_str!("cdp.rs");

    #[test]
    fn registry_entries_are_unique_and_grouped_by_domain() {
        let mut methods = HashSet::new();
        let mut previous_domain = "";
        let mut finished_domains = HashSet::new();
        for entry in COMMANDS {
            assert!(
                methods.insert(entry.method()),
                "duplicate {}",
                entry.method()
            );
            if entry.domain != previous_domain {
                assert!(
                    finished_domains.insert(previous_domain),
                    "domain {} is not contiguous",
                    entry.domain
                );
                previous_domain = entry.domain;
            }
            assert_eq!(entry.kind, EntryKind::Command);
        }
        let mut event_methods = HashSet::new();
        for entry in EVENTS {
            assert!(
                event_methods.insert(entry.method()),
                "duplicate {}",
                entry.method()
            );
            assert_eq!(entry.kind, EntryKind::Event);
        }
    }

    #[test]
    fn every_registry_entry_has_a_dispatch_arm_or_emission_site() {
        for entry in COMMANDS.iter().chain(EVENTS.iter()) {
            let needle = format!("\"{}\"", entry.method());
            assert!(
                CDP_SOURCE.contains(&needle),
                "registry method {} has no literal in cdp.rs dispatch/emission",
                entry.method()
            );
        }
    }

    #[test]
    fn only_implemented_commands_are_advertised() {
        for entry in COMMANDS {
            if entry.is_advertised() {
                assert_eq!(
                    entry.status,
                    CommandStatus::Implemented,
                    "{}",
                    entry.method()
                );
            }
        }
        assert_eq!(
            advertised_domains(),
            [
                "Browser",
                "Target",
                "Page",
                "Runtime",
                "DOM",
                "Input",
                "Network",
                "Storage",
                "Emulation",
                "Schema",
            ]
        );
        assert_eq!(advertised_command_names("Fetch"), Vec::<&str>::new());
        assert_eq!(advertised_command_names("Log"), Vec::<&str>::new());
        assert!(advertised_command_names("Runtime").contains(&"evaluate"));
        assert!(!advertised_command_names("Runtime").contains(&"getProperties"));
    }

    #[test]
    fn unsupported_entries_match_the_explicit_not_supported_arms() {
        let unsupported: Vec<String> = COMMANDS
            .iter()
            .filter(|entry| entry.status == CommandStatus::Unsupported)
            .map(|entry| entry.method())
            .collect();
        assert_eq!(
            unsupported,
            [
                "Network.setExtraHTTPHeaders",
                "Network.emulateNetworkConditions",
                "Security.setIgnoreCertificateErrors",
                "Fetch.enable",
                "Fetch.disable",
            ]
        );
    }
}
