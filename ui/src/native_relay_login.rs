//! A station page is a WebKit view owned by the desktop app. Each window has its
//! own ephemeral cookie store. All AppKit and WebKit work stays on the main thread.
use block2::RcBlock;
use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSBackingStoreType, NSWindow, NSWindowStyleMask};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSHTTPCookie, NSPoint, NSRect, NSSize, NSString, NSURL,
    NSURLRequest,
};
use objc2_web_kit::{
    WKContentWorld, WKHTTPCookieStore, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWebsiteDataStore,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub enum RelayRequest {
    Login(Value),
    Dashboard(Value),
    Verify {
        request: Value,
        observation: Value,
        cancelled: Arc<AtomicBool>,
    },
}

type Reply = Box<dyn FnOnce(Result<Value, String>) + Send>;
pub type RelayHost = Box<dyn Fn(RelayRequest, Reply)>;

#[derive(Default)]
struct Snapshot {
    page: Option<Value>,
    cookies: Option<Vec<Value>>,
}

impl Snapshot {
    fn take(&mut self) -> Option<(Value, Vec<Value>)> {
        // WebKit delivers these in either order. Never consume just one half.
        self.page.as_ref()?;
        self.cookies.as_ref()?;
        Some((self.page.take()?, self.cookies.take()?))
    }
}

pub(crate) struct Browser {
    window: Retained<NSWindow>,
    webview: Retained<WKWebView>,
    cookie_store: Retained<WKHTTPCookieStore>,
    world: Retained<WKContentWorld>,
    url: reqwest::Url,
    snapshot: Option<Rc<RefCell<Snapshot>>>,
    next_check: Instant,
    prefill: Option<Value>,
    password: String,
    cancelled: Arc<AtomicBool>,
}

impl Browser {
    pub(crate) fn open(config: &Value, english: bool) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().expect("desktop relay must run on the main thread");
        let bad_url = if english {
            "Invalid station address."
        } else {
            "站点地址无效。"
        };
        let url =
            reqwest::Url::parse(config["url"].as_str().ok_or(bad_url)?).map_err(|_| bad_url)?;
        let ns_url = NSURL::URLWithString(&NSString::from_str(url.as_str())).ok_or(bad_url)?;
        let request = NSURLRequest::requestWithURL(&ns_url);
        let dashboard = config["session"].is_object();
        let title = match (dashboard, english) {
            (true, true) => "Dashboard",
            (true, false) => "仪表盘",
            (false, true) => "Sign in",
            (false, false) => "登录",
        };
        let frame = NSRect::new(
            NSPoint::new(0., 0.),
            NSSize::new(if dashboard { 1000. } else { 620. }, 680.),
        );
        let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
        let data_store = unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm) };
        let world = unsafe { WKContentWorld::defaultClientWorld(mtm) };
        unsafe { configuration.setWebsiteDataStore(&data_store) };
        if dashboard {
            let script = dashboard_script(config, &url);
            unsafe {
                let script =
                    WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(&script),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        true,
                        &world,
                    );
                configuration.userContentController().addUserScript(&script);
            }
        }
        let webview = unsafe {
            WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &configuration)
        };
        unsafe {
            webview.setAllowsBackForwardNavigationGestures(true);
            if let Some(ua) = config["user_agent"].as_str() {
                webview.setCustomUserAgent(Some(&NSString::from_str(ua)));
            }
        }
        webview.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        let host = url.host_str().ok_or(bad_url)?;
        window.setTitle(&NSString::from_str(&format!("{title} · {host}")));
        // Retained<NSWindow> owns the window past the red close button event.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setMinSize(NSSize::new(400., 380.));
        window.setContentView(Some(&webview));
        window.center();
        let cookie_store = unsafe { data_store.httpCookieStore() };
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cookies = Vec::new();
        if let Some(header) = config["session"]["cookie"].as_str() {
            for pair in header.split(';').map(str::trim).filter(|p| !p.is_empty()) {
                let secure = if url.scheme() == "https" {
                    "; Secure"
                } else {
                    ""
                };
                let line = NSString::from_str(&format!("{pair}; Path=/{secure}"));
                let key = NSString::from_str("Set-Cookie");
                let fields = NSDictionary::<NSString, NSString>::from_slices(&[&*key], &[&*line]);
                let parsed = NSHTTPCookie::cookiesWithResponseHeaderFields_forURL(&fields, &ns_url);
                cookies.extend(parsed.iter());
            }
        }
        window.makeKeyAndOrderFront(None);
        if cookies.is_empty() {
            unsafe { webview.loadRequest(&request) };
        } else {
            let page = webview.clone();
            let closed = cancelled.clone();
            let remaining = std::cell::Cell::new(cookies.len());
            let done = RcBlock::new(move || {
                remaining.set(remaining.get() - 1);
                if remaining.get() == 0 && !closed.load(Ordering::Acquire) {
                    unsafe { page.loadRequest(&request) };
                }
            });
            for cookie in cookies {
                unsafe { cookie_store.setCookie_completionHandler(&cookie, Some(&done)) };
            }
        }
        Ok(Self {
            window,
            webview,
            cookie_store,
            world,
            url,
            snapshot: None,
            next_check: Instant::now(),
            prefill: (!dashboard).then(|| json!([config["username"], config["password"]])),
            password: String::new(),
            cancelled,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.window.isVisible()
    }

    pub(crate) fn poll(
        &mut self,
        ctx: &eframe::egui::Context,
        request: &Value,
    ) -> Option<RelayRequest> {
        if let Some(pair) = self.snapshot.as_ref() {
            let (mut page, cookies) = pair.borrow_mut().take()?;
            self.snapshot = None;
            if page["origin"] != self.url.origin().ascii_serialization() {
                return None;
            }
            if page["filled"] == true {
                self.prefill = None;
            }
            if let Some(password) = page["password"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 4096)
            {
                self.password = password.to_owned();
            }
            if cookies.is_empty() && page["storage"].as_object().is_none_or(|s| s.is_empty()) {
                return None;
            }
            self.next_check = Instant::now() + Duration::from_secs(2);
            page["cookies"] = Value::Array(cookies);
            page["password"] = self.password.as_str().into();
            return Some(RelayRequest::Verify {
                request: request.clone(),
                observation: page,
                cancelled: self.cancelled.clone(),
            });
        }
        if Instant::now() < self.next_check {
            return None;
        }
        self.next_check = Instant::now() + Duration::from_millis(400);
        let current = unsafe { self.webview.URL() }?.absoluteString()?.to_string();
        let current = reqwest::Url::parse(&current).ok()?;
        if current.origin() != self.url.origin() {
            return None;
        }
        let snapshot = Rc::new(RefCell::new(Snapshot::default()));
        self.snapshot = Some(snapshot.clone());
        let target = snapshot.clone();
        let repaint = ctx.clone();
        let script = login_script(&self.url, self.prefill.as_ref());
        let completion = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
            // Navigation can interrupt evaluation. Discard this pair and retry on the next document.
            let page = unsafe { value.as_ref() }
                .and_then(|v| v.downcast_ref::<NSString>())
                .and_then(|s| serde_json::from_str(&s.to_string()).ok())
                .unwrap_or(Value::Null);
            target.borrow_mut().page = Some(page);
            repaint.request_repaint();
        });
        let repaint = ctx.clone();
        let host = self.url.host_str()?.to_owned();
        let secure = self.url.scheme() == "https";
        let cookies = RcBlock::new(move |cookies: NonNull<NSArray<NSHTTPCookie>>| {
            let rows = unsafe { cookies.as_ref() }.iter().filter_map(|cookie| {
                let domain = cookie.domain().to_string().to_ascii_lowercase();
                if (cookie.isSecure() && !secure) || !(domain == host || (domain.starts_with('.') && (host.ends_with(&domain) || host == &domain[1..]))) { return None; }
                Some(json!({"name":cookie.name().to_string(),"value":cookie.value().to_string(),"domain":domain}))
            }).collect();
            snapshot.borrow_mut().cookies = Some(rows);
            repaint.request_repaint();
        });
        unsafe {
            self.webview
                .evaluateJavaScript_inFrame_inContentWorld_completionHandler(
                    &NSString::from_str(&script),
                    None,
                    &self.world,
                    Some(&completion),
                );
            self.cookie_store.getAllCookies(&cookies);
        }
        None
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        unsafe { self.webview.stopLoading() };
        if self.is_open() {
            self.window.close();
        }
    }
}

fn login_script(url: &reqwest::Url, prefill: Option<&Value>) -> String {
    let origin = json!(url.origin().ascii_serialization());
    let path = json!(url.path());
    let fields = prefill.unwrap_or(&Value::Null);
    format!(
        r#"(() => {{
        if (location.origin !== {origin}) return null;
        const login = location.pathname.replace(/\/$/, '') === {path};
        const p = login && document.querySelector('input[type=password]:not([autocomplete=new-password])');
        const fields = {fields};
        if (p && fields) {{
            const u = document.querySelector('input[type=email],input[autocomplete=username],input[name*=user i],input[name*=email i],input[id*=user i],input[id*=email i]');
            const set = (e, value) => {{
                if (!e || !value || e.value || e === document.activeElement) return;
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(e, value);
                e.dispatchEvent(new Event('input', {{bubbles:true}}));
                e.dispatchEvent(new Event('change', {{bubbles:true}}));
            }};
            set(u, fields[0]);
            if (!u || !fields[0] || u.value === fields[0]) set(p, fields[1]);
        }}
        const storage = {{}};
        for (const key of ['auth_token','access_token','accessToken','token','refresh_token','id','user_id','userId','new-api-user','user','auth_user']) {{
            const value = localStorage.getItem(key);
            if (value && value.length <= 32768) storage[key] = value;
        }}
        return JSON.stringify({{origin:location.origin, filled:!!p, storage, password:p?.value || ''}});
    }})()"#
    )
}

fn dashboard_script(config: &Value, url: &reqwest::Url) -> String {
    let origin = json!(url.origin().ascii_serialization());
    let session = &config["session"];
    let profile = json!({"id": config["user_id"], "username": config["username"], "token": session["access_token"]});
    let key = if config["type"] == "newapi" {
        "user"
    } else {
        "auth_user"
    };
    let storage = json!({key:profile.to_string(), "auth_token":session["access_token"], "access_token":session["access_token"],"refresh_token":session["refresh_token"]});
    format!(
        r#"(() => {{
        if (location.origin !== {origin} || sessionStorage.getItem('young-router-restored')) return;
        for (const [key, value] of Object.entries({storage})) if (value) localStorage.setItem(key, value);
        sessionStorage.setItem('young-router-restored','1');
    }})()"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_waits_for_both_callbacks_in_either_order() {
        for page_first in [true, false] {
            let mut pair = Snapshot::default();
            if page_first {
                pair.page = Some(json!({"filled":true}));
            } else {
                pair.cookies = Some(vec![]);
            }
            assert!(pair.take().is_none());
            if page_first {
                pair.cookies = Some(vec![]);
            } else {
                pair.page = Some(json!({"filled":true}));
            }
            assert_eq!(pair.take(), Some((json!({"filled":true}), vec![])));
            assert!(pair.take().is_none());
        }
    }
}
