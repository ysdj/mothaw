//! Native macOS URL-scheme routing for `young-router://...` links.
//!
//! The original AppKit host accepts links registered in its Info.plist and
//! forwards the result to the shared window manager.  Rust runs one managed
//! window, so links select the matching workspace page (or hide the window for
//! `home`) and open the same child surfaces as the original host.

use percent_encoding::percent_decode_str;

pub(crate) const SCHEME: &str = "young-router";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogTab {
    Requests,
    RouteTrace,
    Service,
    Actions,
    Recovery,
    OnlineUsage,
    ScheduledTasks,
}

impl LogTab {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Requests => "requests",
            Self::RouteTrace => "route-trace",
            Self::Service => "service",
            Self::Actions => "actions",
            Self::Recovery => "recovery",
            Self::OnlineUsage => "online-usage",
            Self::ScheduledTasks => "scheduled-tasks",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "requests" => Self::Requests,
            "route-trace" => Self::RouteTrace,
            "service" => Self::Service,
            "actions" => Self::Actions,
            "recovery" => Self::Recovery,
            "online-usage" => Self::OnlineUsage,
            "scheduled-tasks" => Self::ScheduledTasks,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Home,
    General,
    Providers,
    Runtime,
    Codex,
    Claude,
    Data,
    ProviderWizard,
    FileEditor,
    WebdavSettings,
    CodexApiSettings,
    ClaudeApiSettings,
    RouteNote,
    Logs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeepLink {
    /// The original host's development trigger.  The Rust UI has no reloadable
    /// JavaScript bundle, so it is recognized and otherwise has no effect.
    Reload,
    Open {
        route: Route,
        log_tab: Option<LogTab>,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct QueryItem {
    name: String,
    value: Option<String>,
}

fn native_route(name: &str) -> Option<Route> {
    Some(match name {
        "home" => Route::Home,
        "general-settings" => Route::General,
        "providers-models" => Route::Providers,
        "codex-settings" => Route::Codex,
        "claude-settings" => Route::Claude,
        "runtime-settings" => Route::Runtime,
        "data-management" => Route::Data,
        "provider-wizard" => Route::ProviderWizard,
        "file-editor" => Route::FileEditor,
        "webdav-settings" => Route::WebdavSettings,
        "codex-api-settings" => Route::CodexApiSettings,
        "claude-api-settings" => Route::ClaudeApiSettings,
        "route-note" => Route::RouteNote,
        "logs" => Route::Logs,
        _ => return None,
    })
}

fn percent_decoded(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().into_owned()
}

fn query_items(query: Option<&str>) -> Vec<QueryItem> {
    let Some(query) = query else {
        return Vec::new();
    };
    // NSURLComponents reports no items for an empty query, but a query made
    // only of separators produces one nameless item per segment.
    if query.is_empty() {
        return Vec::new();
    }
    query
        .split('&')
        .map(|segment| match segment.split_once('=') {
            Some((name, value)) => QueryItem {
                name: percent_decoded(name),
                value: Some(percent_decoded(value)),
            },
            None => QueryItem {
                name: percent_decoded(segment),
                value: None,
            },
        })
        .collect()
}

fn authority_host(authority: &str) -> Option<&str> {
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);
    if host_port.starts_with('[') {
        // A bracketed IPv6 authority never names one of the route hosts.
        return Some(host_port);
    }
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host);
    (!host.is_empty()).then_some(host)
}

/// Parse one URL exactly as the original AppKit delegate consumes it.
///
/// Foundation's `NSURL` preserves the scheme and host case and percent-decodes
/// the path and query items.  The original compares scheme, host and route
/// names case-sensitively; only `logs` reads a single `tab` query item.
pub(crate) fn parse_url(scheme: &str, raw: &str) -> Option<DeepLink> {
    let (before_fragment, _) = raw.split_once('#').unwrap_or((raw, ""));
    let (before_query, query) = match before_fragment.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (before_fragment, None),
    };
    let (raw_scheme, remainder) = before_query.split_once(':')?;
    if raw_scheme != scheme {
        return None;
    }
    let rest = remainder.strip_prefix("//")?;
    let path_start = rest.find('/').unwrap_or(rest.len());
    let host = authority_host(&rest[..path_start])?;
    if host == "reload" {
        return Some(DeepLink::Reload);
    }
    if host != "open" {
        return None;
    }
    let decoded_path = percent_decoded(&rest[path_start..]);
    let route_name = decoded_path.trim_matches('/');
    let route = match route_name {
        "relay-accounts" => Route::Providers,
        "relay-add" => Route::ProviderWizard,
        other => native_route(other)?,
    };
    let log_tab = if route == Route::Logs {
        let items = query_items(query);
        if items.len() == 1 && items[0].name == "tab" {
            items[0].value.as_deref().and_then(LogTab::parse)
        } else {
            None
        }
    } else {
        None
    };
    Some(DeepLink::Open { route, log_tab })
}

#[cfg(target_os = "macos")]
mod apple_events {
    use super::{DeepLink, SCHEME, parse_url};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AllocAnyThread, define_class, msg_send, sel};
    use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSObject};
    use std::sync::{Mutex, OnceLock};

    // FourCharCode constants from CarbonCore's AppleEvents headers.  Both the
    // Internet event class and the get-URL event ID are `GURL`.
    const INTERNET_EVENT_CLASS: u32 = 0x4755_524c;
    const AE_GET_URL: u32 = 0x4755_524c;
    const KEY_DIRECT_OBJECT: u32 = 0x2d2d_2d2d;

    static RECEIVED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static WAKE: Mutex<Option<eframe::egui::Context>> = Mutex::new(None);
    static HANDLER: OnceLock<Retained<DeepLinkHandler>> = OnceLock::new();

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and this class has no
        // instance variables or custom lifetime.
        #[unsafe(super = NSObject)]
        struct DeepLinkHandler;

        impl DeepLinkHandler {
            #[unsafe(method(handleGetURL:withReplyEvent:))]
            fn handle_get_url(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                let Some(descriptor) = event.paramDescriptorForKeyword(KEY_DIRECT_OBJECT) else {
                    return;
                };
                let Some(url) = descriptor.stringValue() else {
                    return;
                };
                if let Ok(mut queue) = RECEIVED.lock() {
                    queue.push(url.to_string());
                }
                if let Ok(wake) = WAKE.lock()
                    && let Some(context) = wake.as_ref()
                {
                    context.request_repaint();
                }
            }
        }
    );

    fn new_handler() -> Retained<DeepLinkHandler> {
        // SAFETY: NSObject's init has this exact signature and the class has no
        // instance variables to initialize.
        unsafe { msg_send![DeepLinkHandler::alloc(), init] }
    }

    pub(super) fn install() {
        // Idempotent: winit registers its own NSApplicationDelegate before the
        // first frame.  Registering again from the running app ensures this
        // handler is the current GURL handler after AppKit has initialized.
        let handler = HANDLER.get_or_init(new_handler);
        let manager = NSAppleEventManager::sharedAppleEventManager();
        let object: &AnyObject = handler.as_ref();
        // SAFETY: the object implements handleGetURL:withReplyEvent: with the
        // exact AppKit Apple-event handler signature.
        unsafe {
            manager.setEventHandler_andSelector_forEventClass_andEventID(
                object,
                sel!(handleGetURL:withReplyEvent:),
                INTERNET_EVENT_CLASS,
                AE_GET_URL,
            );
        }
    }

    pub(super) fn attach_context(context: eframe::egui::Context) {
        if let Ok(mut wake) = WAKE.lock() {
            *wake = Some(context);
        }
    }

    pub(super) fn take_pending() -> Vec<DeepLink> {
        let raw = RECEIVED
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        raw.into_iter()
            .filter_map(|url| parse_url(SCHEME, &url))
            .collect()
    }
}

pub(crate) fn install() {
    #[cfg(target_os = "macos")]
    apple_events::install();
}

pub(crate) fn attach_context(context: eframe::egui::Context) {
    #[cfg(target_os = "macos")]
    apple_events::attach_context(context);
    #[cfg(not(target_os = "macos"))]
    let _ = context;
}

pub(crate) fn take_pending() -> Vec<DeepLink> {
    #[cfg(target_os = "macos")]
    {
        apple_events::take_pending()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(route: Route, log_tab: Option<LogTab>) -> Option<DeepLink> {
        Some(DeepLink::Open { route, log_tab })
    }

    #[test]
    fn native_scheme_is_the_registered_route_scheme() {
        assert_eq!(SCHEME, "young-router");
    }

    #[test]
    fn accepts_every_route_title_the_original_host_lists() {
        for (name, route) in [
            ("home", Route::Home),
            ("general-settings", Route::General),
            ("providers-models", Route::Providers),
            ("codex-settings", Route::Codex),
            ("claude-settings", Route::Claude),
            ("runtime-settings", Route::Runtime),
            ("data-management", Route::Data),
            ("provider-wizard", Route::ProviderWizard),
            ("file-editor", Route::FileEditor),
            ("webdav-settings", Route::WebdavSettings),
            ("codex-api-settings", Route::CodexApiSettings),
            ("claude-api-settings", Route::ClaudeApiSettings),
            ("route-note", Route::RouteNote),
            ("logs", Route::Logs),
        ] {
            assert_eq!(
                parse_url(SCHEME, &format!("young-router://open/{name}")),
                open(route, None),
                "{name}"
            );
        }
    }

    #[test]
    fn legacy_relay_routes_resolve_to_the_unified_provider_workspace() {
        assert_eq!(
            parse_url(SCHEME, "young-router://open/relay-accounts"),
            open(Route::Providers, None)
        );
        assert_eq!(
            parse_url(SCHEME, "young-router://open/relay-add"),
            open(Route::ProviderWizard, None)
        );
    }

    #[test]
    fn reload_links_ignore_paths_and_queries_like_the_original_trigger() {
        for url in [
            "young-router://reload",
            "young-router://reload/",
            "young-router://reload/anything?tab=service",
            "young-router://reload#fragment",
            "young-router://reload:80",
        ] {
            assert_eq!(parse_url(SCHEME, url), Some(DeepLink::Reload), "{url}");
        }
    }

    #[test]
    fn logs_accept_one_allowed_tab_query_item_and_nothing_else() {
        let tabs = [
            ("requests", LogTab::Requests),
            ("route-trace", LogTab::RouteTrace),
            ("service", LogTab::Service),
            ("actions", LogTab::Actions),
            ("recovery", LogTab::Recovery),
            ("online-usage", LogTab::OnlineUsage),
            ("scheduled-tasks", LogTab::ScheduledTasks),
        ];
        for (name, tab) in tabs {
            assert_eq!(
                parse_url(SCHEME, &format!("young-router://open/logs?tab={name}")),
                open(Route::Logs, Some(tab)),
                "{name}"
            );
        }
        assert_eq!(
            parse_url(SCHEME, "young-router://open/logs?%74ab=route-trace"),
            open(Route::Logs, Some(LogTab::RouteTrace))
        );
        assert_eq!(
            parse_url(SCHEME, "young-router://open/logs?tab=requests#fragment"),
            open(Route::Logs, Some(LogTab::Requests))
        );

        for url in [
            "young-router://open/logs",
            "young-router://open/logs?",
            "young-router://open/logs?tab",
            "young-router://open/logs?tab=",
            "young-router://open/logs?tab=bad",
            "young-router://open/logs?tab=requests&",
            "young-router://open/logs?&&tab=requests",
            "young-router://open/logs?tab=requests&x=1",
            "young-router://open/logs?tab=requests&tab=service",
            "young-router://open/logs?tab=requests+service",
            "young-router://open/logs??tab=service",
            "young-router://open/logs#fragment?tab=service",
        ] {
            assert_eq!(parse_url(SCHEME, url), open(Route::Logs, None), "{url}");
        }
        assert_eq!(
            parse_url(SCHEME, "young-router://open/providers-models?tab=service"),
            open(Route::Providers, None)
        );
    }

    #[test]
    fn percent_decodes_paths_and_trims_edge_slashes_like_nsurl() {
        for url in [
            "young-router://open///providers-models///",
            "young-router://open/providers%2Dmodels",
            "young-router://open/%70roviders-models",
            "young-router://open//providers-models//",
        ] {
            assert_eq!(
                parse_url(SCHEME, url),
                open(Route::Providers, None),
                "{url}"
            );
        }
        assert_eq!(
            parse_url(SCHEME, "young-router://user@open:80/logs?tab=service"),
            open(Route::Logs, Some(LogTab::Service))
        );
    }

    #[test]
    fn rejects_unknown_links_without_guessing_a_route() {
        for url in [
            "http://open/runtime-settings",
            "young-router://unknown/logs",
            "young-router://open/unknown",
            "young-router://open/",
            "young-router://open",
            "young-router:open/logs",
            "young-router:/open/logs",
            "young-router://open/providers-models/extra",
            "young-router://open/%zz",
            "YOUNG-ROUTER://open/logs",
            "young-router://OPEN/logs",
            "young-router://open/Providers-Models",
            "young-router://open/logs/../general-settings",
            "",
        ] {
            assert_eq!(parse_url(SCHEME, url), None, "{url}");
        }
        for url in [
            "young-router://reloadish",
            "young-router://openish/logs",
            "young-router://reload.",
        ] {
            assert_eq!(parse_url(SCHEME, url), None, "{url}");
        }
    }
}
