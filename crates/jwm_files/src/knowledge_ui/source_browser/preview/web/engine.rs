//! Minimal runtime binding to WebKitGTK 6. Files retains its native reader on
//! systems that only ship the GTK3 WebKit API.

use glib::translate::{ToGlibPtr, from_glib, from_glib_full, from_glib_none};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    net::{Ipv4Addr, TcpListener},
    rc::Rc,
    sync::OnceLock,
};

type Pointer = *mut c_void;
type Constructor = unsafe extern "C" fn() -> Pointer;
type GetObject = unsafe extern "C" fn(Pointer) -> Pointer;
type GetString = unsafe extern "C" fn(Pointer) -> *const c_char;
type Notify = unsafe extern "C" fn(Pointer);
type SchemeHandler = unsafe extern "C" fn(Pointer, Pointer);

type FindSearch = unsafe extern "C" fn(Pointer, *const c_char, u32, u32);
struct FindApi {
    get: GetObject,
    search: FindSearch,
    finish: Notify,
    next: Notify,
    previous: Notify,
}
fn find_api(library: Pointer) -> Option<FindApi> {
    fn symbol(library: Pointer, name: &CStr) -> Option<Pointer> {
        let entry = unsafe { libc::dlsym(library, name.as_ptr()) };
        (!entry.is_null()).then_some(entry)
    }
    // Signatures and guint/FindOptions widths match installed WebKitGTK6 public
    // WebKitFindController.h and WebKit-6.0.gir. Missing find symbols do not
    // disable the existing isolated renderer.
    Some(FindApi {
        get: unsafe {
            std::mem::transmute::<Pointer, GetObject>(symbol(
                library,
                c"webkit_web_view_get_find_controller",
            )?)
        },
        search: unsafe {
            std::mem::transmute::<Pointer, FindSearch>(symbol(
                library,
                c"webkit_find_controller_search",
            )?)
        },
        finish: unsafe {
            std::mem::transmute::<Pointer, Notify>(symbol(
                library,
                c"webkit_find_controller_search_finish",
            )?)
        },
        next: unsafe {
            std::mem::transmute::<Pointer, Notify>(symbol(
                library,
                c"webkit_find_controller_search_next",
            )?)
        },
        previous: unsafe {
            std::mem::transmute::<Pointer, Notify>(symbol(
                library,
                c"webkit_find_controller_search_previous",
            )?)
        },
    })
}

type GetType = unsafe extern "C" fn() -> glib::ffi::GType;
type RegisterCors = unsafe extern "C" fn(Pointer, *const c_char);
type RegisterScheme = unsafe extern "C" fn(Pointer, *const c_char, SchemeHandler, Pointer, Notify);
type ProxyNew = unsafe extern "C" fn(*const c_char, *const *const c_char) -> Pointer;
type SetProxy = unsafe extern "C" fn(Pointer, c_int, Pointer);
type LoadHtml = unsafe extern "C" fn(Pointer, *const c_char, *const c_char);
type Respond = unsafe extern "C" fn(Pointer, Pointer);
type RespondError = unsafe extern "C" fn(Pointer, *mut glib::ffi::GError);
type NewResponse = unsafe extern "C" fn(Pointer, i64) -> Pointer;
type SetResponseType = unsafe extern "C" fn(Pointer, *const c_char);
type NewHeaders = unsafe extern "C" fn(c_int) -> Pointer;
type AddHeader = unsafe extern "C" fn(Pointer, *const c_char, *const c_char);
type Evaluate = unsafe extern "C" fn(
    Pointer,
    *const c_char,
    isize,
    *const c_char,
    *const c_char,
    Pointer,
    SchemeHandler3,
    Pointer,
);
type FinishEvaluate =
    unsafe extern "C" fn(Pointer, Pointer, *mut *mut glib::ffi::GError) -> Pointer;
type JavaScriptString = unsafe extern "C" fn(Pointer) -> *mut c_char;

struct Api {
    find: Option<FindApi>,
    view_type: GetType,
    context: Constructor,
    session: Constructor,
    security: GetObject,
    register_cors: RegisterCors,
    register_scheme: RegisterScheme,
    proxy_new: ProxyNew,
    proxy_free: Notify,
    set_proxy: SetProxy,
    settings: GetObject,
    load_html: LoadHtml,
    stop: Notify,
    action: GetObject,
    navigation_request: GetObject,
    request_uri: GetString,
    policy_ignore: Notify,
    permission_deny: Notify,
    resource_uri: GetString,
    resource_method: GetString,
    respond: Respond,
    respond_error: RespondError,
    response: NewResponse,
    response_type: SetResponseType,
    response_headers: Respond,
    headers_new: NewHeaders,
    header_add: AddHeader,
    evaluate: Evaluate,
    evaluate_finish: FinishEvaluate,
    javascript_string: JavaScriptString,
}

type SchemeHandler3 = unsafe extern "C" fn(Pointer, Pointer, Pointer);

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        // GTK/GIO objects are all passed through their public ABI. The library
        // stays mapped for the lifetime of the process once it has loaded.
        let library = unsafe {
            libc::dlopen(
                c"libwebkitgtk-6.0.so.4".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if library.is_null() {
            return None;
        }
        macro_rules! symbol {
            ($ty:ty, $name:literal) => {{
                let name =
                    CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).expect("C symbol");
                let entry = unsafe { libc::dlsym(library, name.as_ptr()) };
                if entry.is_null() {
                    unsafe { libc::dlclose(library) };
                    return None;
                }
                // The field type is the matching declaration from the GTK6 API.
                unsafe { std::mem::transmute::<Pointer, $ty>(entry) }
            }};
        }
        Some(Api {
            find: find_api(library),
            view_type: symbol!(GetType, "webkit_web_view_get_type"),
            context: symbol!(Constructor, "webkit_web_context_new"),
            session: symbol!(Constructor, "webkit_network_session_new_ephemeral"),
            security: symbol!(GetObject, "webkit_web_context_get_security_manager"),
            register_cors: symbol!(
                RegisterCors,
                "webkit_security_manager_register_uri_scheme_as_cors_enabled"
            ),
            register_scheme: symbol!(RegisterScheme, "webkit_web_context_register_uri_scheme"),
            proxy_new: symbol!(ProxyNew, "webkit_network_proxy_settings_new"),
            proxy_free: symbol!(Notify, "webkit_network_proxy_settings_free"),
            set_proxy: symbol!(SetProxy, "webkit_network_session_set_proxy_settings"),
            settings: symbol!(GetObject, "webkit_web_view_get_settings"),
            load_html: symbol!(LoadHtml, "webkit_web_view_load_html"),
            stop: symbol!(Notify, "webkit_web_view_stop_loading"),
            action: symbol!(
                GetObject,
                "webkit_navigation_policy_decision_get_navigation_action"
            ),
            navigation_request: symbol!(GetObject, "webkit_navigation_action_get_request"),
            request_uri: symbol!(GetString, "webkit_uri_request_get_uri"),
            policy_ignore: symbol!(Notify, "webkit_policy_decision_ignore"),
            permission_deny: symbol!(Notify, "webkit_permission_request_deny"),
            resource_uri: symbol!(GetString, "webkit_uri_scheme_request_get_uri"),
            resource_method: symbol!(GetString, "webkit_uri_scheme_request_get_http_method"),
            respond: symbol!(Respond, "webkit_uri_scheme_request_finish_with_response"),
            respond_error: symbol!(RespondError, "webkit_uri_scheme_request_finish_error"),
            response: symbol!(NewResponse, "webkit_uri_scheme_response_new"),
            response_type: symbol!(
                SetResponseType,
                "webkit_uri_scheme_response_set_content_type"
            ),
            response_headers: symbol!(Respond, "webkit_uri_scheme_response_set_http_headers"),
            headers_new: symbol!(NewHeaders, "soup_message_headers_new"),
            header_add: symbol!(AddHeader, "soup_message_headers_append"),
            evaluate: symbol!(Evaluate, "webkit_web_view_evaluate_javascript"),
            evaluate_finish: symbol!(FinishEvaluate, "webkit_web_view_evaluate_javascript_finish"),
            javascript_string: symbol!(JavaScriptString, "jsc_value_to_string"),
        })
    })
    .as_ref()
}

pub(super) struct Finder {
    object: glib::Object,
    _view: gtk::Widget,
}
impl Finder {
    pub(super) fn object(&self) -> &glib::Object {
        &self.object
    }
    pub(super) fn search(&self, text: &str, case: bool) -> bool {
        let Some(find) = api().and_then(|api| api.find.as_ref()) else {
            return false;
        };
        if text.is_empty() || text.len() > 4096 {
            return false;
        }
        let Ok(text) = CString::new(text) else {
            return false;
        };
        // CASE_INSENSITIVE=1, WRAP_AROUND=16; bound match highlighting/counting.
        unsafe {
            (find.search)(
                self.object.as_ptr().cast(),
                text.as_ptr(),
                16 | u32::from(!case),
                10000,
            )
        };
        true
    }
    pub(super) fn next(&self) {
        if let Some(find) = api().and_then(|api| api.find.as_ref()) {
            unsafe { (find.next)(self.object.as_ptr().cast()) };
        }
    }
    pub(super) fn previous(&self) {
        if let Some(find) = api().and_then(|api| api.find.as_ref()) {
            unsafe { (find.previous)(self.object.as_ptr().cast()) };
        }
    }
    pub(super) fn finish(&self) {
        if let Some(find) = api().and_then(|api| api.find.as_ref()) {
            unsafe { (find.finish)(self.object.as_ptr().cast()) };
        }
    }
}

pub(super) struct Engine {
    widget: gtk::Widget,
    stop_on_drop: bool,
}

impl Engine {
    pub(super) fn new(html: &str, resources: Rc<super::Resources>) -> Result<Self, String> {
        let api = api().ok_or("交互预览需要 WebKitGTK 6 运行时。")?;
        let html = CString::new(html).map_err(|_| "报告含有无效空字符。")?;
        // The default proxy is a bound, unused loopback port owned by the view.
        // Even a browser feature not covered by a report's CSP cannot make HTTP
        // requests on the user's network or through their configured proxies.
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| error.to_string())?;
        let proxy_uri = CString::new(format!(
            "http://{}",
            listener.local_addr().map_err(|error| error.to_string())?
        ))
        .map_err(|error| error.to_string())?;
        // SAFETY: The APIs are called on the GTK UI thread. Owning C returns are
        // transferred into glib Objects. WebKit keeps references to the context,
        // settings and session it uses after the Rust locals are dropped.
        let (view_type, context, session): (glib::Type, glib::Object, glib::Object) = unsafe {
            (
                from_glib((api.view_type)()),
                from_glib_full((api.context)().cast()),
                from_glib_full((api.session)().cast()),
            )
        };
        unsafe {
            let settings = (api.proxy_new)(proxy_uri.as_ptr(), std::ptr::null());
            if settings.is_null() {
                return Err("无法创建交互预览的隔离网络会话。".into());
            }
            // WebKitNetworkProxyMode::CUSTOM = 2.
            (api.set_proxy)(session.as_ptr().cast(), 2, settings);
            (api.proxy_free)(settings);
            (api.register_cors)(
                (api.security)(context.as_ptr().cast()),
                c"jwm-report".as_ptr(),
            );
            (api.register_scheme)(
                context.as_ptr().cast(),
                c"jwm-report".as_ptr(),
                resource_request,
                Box::into_raw(Box::new(resources)).cast(),
                drop_resources,
            );
        }
        let widget = glib::Object::builder_with_type(view_type)
            .property("web-context", &context)
            .property("network-session", &session)
            .build()
            .downcast::<gtk::Widget>()
            .map_err(|_| "WebKitGTK 未提供 GTK4 预览控件。")?;
        let settings: glib::Object =
            unsafe { from_glib_none((api.settings)(widget.as_ptr().cast()).cast()) };
        for property in [
            "allow-file-access-from-file-urls",
            "allow-universal-access-from-file-urls",
            "javascript-can-access-clipboard",
            "javascript-can-open-windows-automatically",
            "enable-html5-local-storage",
            "enable-dns-prefetching",
            "enable-webrtc",
            "enable-developer-extras",
            "enable-web-audio",
        ] {
            if settings.find_property(property).is_some() {
                settings.set_property(property, false);
            }
        }
        widget.connect_local("decide-policy", false, move |args| {
            let decision = args[1].get::<glib::Object>().ok()?;
            // The enum is supplied by the dynamically loaded library. Response
            // policy passes only for the main document and allowed assets.
            let kind = unsafe { glib::gobject_ffi::g_value_get_enum(args[2].to_glib_none().0) };
            let allowed = kind == 0
                && unsafe {
                    let action = (api.action)(decision.as_ptr().cast());
                    if action.is_null() {
                        false
                    } else {
                        let request = (api.navigation_request)(action);
                        !request.is_null() && allowed_navigation((api.request_uri)(request))
                    }
                };
            if kind == 2 || allowed {
                return Some(false.to_value());
            }
            unsafe { (api.policy_ignore)(decision.as_ptr().cast()) };
            Some(true.to_value())
        });
        widget.connect_local("permission-request", false, move |args| {
            let request = args[1].get::<glib::Object>().ok()?;
            unsafe { (api.permission_deny)(request.as_ptr().cast()) };
            Some(true.to_value())
        });
        // Tying the listener to the network session also covers WebKit's
        // asynchronous process teardown after the view itself has been removed.
        session.connect_local("notify", false, move |_| {
            let _ = &listener;
            None
        });
        widget.set_widget_name("jwm-knowledge-interactive-view");
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        unsafe { (api.load_html)(widget.as_ptr().cast(), html.as_ptr(), std::ptr::null()) };
        Ok(Self {
            widget,
            stop_on_drop: true,
        })
    }

    pub(super) fn finder(&self) -> Option<Finder> {
        let find = api()?.find.as_ref()?;
        let object = unsafe { (find.get)(self.widget.as_ptr().cast()) };
        if object.is_null() {
            return None;
        }
        Some(Finder {
            object: unsafe { from_glib_none(object.cast()) },
            _view: self.widget.clone(),
        })
    }

    pub(super) fn widget(&self) -> &gtk::Widget {
        &self.widget
    }

    // An asynchronous read handle must not stop the owner's WebKit load on drop.
    pub(super) fn evaluation_handle(&self) -> Self {
        Self {
            widget: self.widget.clone(),
            stop_on_drop: false,
        }
    }

    pub(super) async fn evaluate(&self, javascript: &str) -> Result<String, String> {
        use futures_channel::oneshot;
        type Reply = oneshot::Sender<Result<String, String>>;

        unsafe extern "C" fn done(view: Pointer, result: Pointer, data: Pointer) {
            let reply = unsafe { Box::<Reply>::from_raw(data.cast()) };
            let Some(api) = api() else { return };
            let mut error = std::ptr::null_mut();
            let result = unsafe { (api.evaluate_finish)(view, result, &mut error) };
            let text = if result.is_null() {
                let error: glib::Error = unsafe { from_glib_full(error) };
                Err(error.to_string())
            } else {
                let result: glib::Object = unsafe { from_glib_full(result.cast()) };
                let string: glib::GString =
                    unsafe { from_glib_full((api.javascript_string)(result.as_ptr().cast())) };
                Ok(string.into())
            };
            let _ = reply.send(text);
        }

        let api = api().ok_or("WebKit unavailable")?;
        let (send, receive) = oneshot::channel();
        unsafe {
            (api.evaluate)(
                self.widget.as_ptr().cast(),
                javascript.as_ptr().cast(),
                javascript.len() as isize,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                done,
                Box::into_raw(Box::new(send)).cast(),
            );
        }
        receive
            .await
            .map_err(|_| "WebKit evaluation cancelled".to_owned())?
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.stop_on_drop
            && let Some(api) = api()
        {
            unsafe { (api.stop)(self.widget.as_ptr().cast()) };
        }
    }
}

unsafe fn allowed_navigation(uri: *const c_char) -> bool {
    if uri.is_null() {
        return false;
    }
    let uri = unsafe { CStr::from_ptr(uri) }.to_bytes();
    matches!(
        uri.split(|byte| *byte == b'#').next(),
        Some(b"about:blank" | b"about:srcdoc")
    )
}

unsafe extern "C" fn drop_resources(data: Pointer) {
    // Provided by Engine::new and freed exactly once by WebKit.
    drop(unsafe { Box::<Rc<super::Resources>>::from_raw(data.cast()) });
}

unsafe extern "C" fn resource_request(request: Pointer, data: Pointer) {
    let Some(api) = api() else { return };
    let resources = unsafe { &*data.cast::<Rc<super::Resources>>() };
    let request: glib::Object = unsafe { from_glib_none(request.cast()) };
    let uri = unsafe {
        (api.resource_uri)(request.as_ptr().cast())
            .as_ref()
            .map(|pointer| CStr::from_ptr(pointer))
    };
    let method = unsafe {
        (api.resource_method)(request.as_ptr().cast())
            .as_ref()
            .map(|pointer| CStr::from_ptr(pointer))
    };
    let Some(uri) = uri.and_then(|uri| uri.to_str().ok()) else {
        fail(api, &request);
        return;
    };
    if method.is_some_and(|method| method != c"GET" && method != c"HEAD") {
        fail(api, &request);
        return;
    }
    let Some(asset) = resources.obtain(uri) else {
        fail(api, &request);
        return;
    };
    glib::spawn_future_local(async move {
        let Some((data, kind)) = asset.read().await else {
            fail(api, &request);
            return;
        };
        let bytes = glib::Bytes::from_owned(data);
        let stream = gio::MemoryInputStream::from_bytes(&bytes);
        unsafe {
            let response: glib::Object =
                from_glib_full((api.response)(stream.as_ptr().cast(), bytes.len() as i64).cast());
            (api.response_type)(response.as_ptr().cast(), kind.as_ptr());
            // SOUP_MESSAGE_HEADERS_RESPONSE = 1; set_http_headers takes ownership.
            let headers = (api.headers_new)(1);
            (api.header_add)(
                headers,
                c"Access-Control-Allow-Origin".as_ptr(),
                c"*".as_ptr(),
            );
            (api.header_add)(
                headers,
                c"X-Content-Type-Options".as_ptr(),
                c"nosniff".as_ptr(),
            );
            (api.header_add)(headers, c"Cache-Control".as_ptr(), c"no-store".as_ptr());
            (api.response_headers)(response.as_ptr().cast(), headers);
            (api.respond)(request.as_ptr().cast(), response.as_ptr().cast());
        }
    });
}

fn fail(api: &Api, request: &glib::Object) {
    let error = glib::Error::new(gio::IOErrorEnum::NotFound, "资源未授权或不可用。");
    unsafe { (api.respond_error)(request.as_ptr().cast(), error.to_glib_none().0) };
}
