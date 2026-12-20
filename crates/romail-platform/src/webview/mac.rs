//! The `WKWebView` behind full-HTML mail (see the module documentation in
//! `webview/mod.rs`). Main thread only.

use super::WebViewEvent;
use super::policy::{
    self, FitStep, MEASURE_SCRIPT, NavigationDecision, NavigationKind, NavigationRequest,
};
use block2::RcBlock;
use dispatch2::MainThreadBound;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSColor, NSEvent, NSMenu, NSMenuItem,
    NSUserInterfaceItemIdentification, NSView,
};
use objc2_foundation::{NSError, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKNavigation, WKNavigationAction, WKNavigationActionPolicy,
    WKNavigationDelegate, WKWebView, WKWebViewConfiguration, WKWebsiteDataStore,
};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Duration;

type Sink = Rc<dyn Fn(WebViewEvent)>;

/// How long the width has to stay put before the content is measured
/// again (a live resize sends a frame change per frame).
const REMEASURE_DELAY: Duration = Duration::from_millis(120);
/// Zoom-and-measure rounds per measurement (a fit converges in one).
const MAX_FIT_ROUNDS: u8 = 3;

fn emit(sink: &RefCell<Option<Sink>>, event: WebViewEvent) {
    // Clone out of the cell first: the receiver may drop the web view.
    let sink = sink.borrow().clone();
    if let Some(sink) = sink {
        sink(event);
    }
}

struct ViewIvars {
    sink: RefCell<Option<Sink>>,
    /// GPUI's own view: vertical scrolling over the message goes there, so
    /// the conversation scrolls as one.
    scroll_target: RefCell<Option<Weak<NSView>>>,
    /// The page has finished its one load.
    loaded: Cell<bool>,
    /// The width the content was last measured at.
    measured_width: Cell<f64>,
    /// Bumped by every width change; a measurement of an older width is
    /// dropped.
    generation: Cell<u64>,
    zoom: Cell<f64>,
}

define_class!(
    // SAFETY: WKWebView may be subclassed; the overrides call super and
    // keep its contracts. No Drop impl; ivars are plain cells.
    #[unsafe(super(WKWebView, NSView, objc2_app_kit::NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RomailMailWebView"]
    #[ivars = ViewIvars]
    struct RomailWebView;

    impl RomailWebView {
        /// The view is as tall as its content, so a vertical scroll belongs
        /// to the conversation around it. A sideways one (mail wider than
        /// the column even at the smallest zoom) stays here.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let sideways = event.scrollingDeltaX().abs() > event.scrollingDeltaY().abs();
            if !sideways {
                let target = self
                    .ivars()
                    .scroll_target
                    .borrow()
                    .as_ref()
                    .and_then(Weak::load);
                if let Some(target) = target {
                    // SAFETY: `scrollWheel:` on a live NSView with a live event.
                    unsafe {
                        let _: () = msg_send![&*target, scrollWheel: event];
                    }
                    return;
                }
            }
            // SAFETY: forwarding the same message to WKWebView.
            unsafe {
                let _: () = msg_send![super(self), scrollWheel: event];
            }
        }

        /// GPUI sets the frame from the element's bounds every frame; a
        /// new width reflows the mail, so measure it again once it settles.
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: forwarding the same message to WKWebView.
            unsafe {
                let _: () = msg_send![super(self), setFrameSize: size];
            }
            self.width_may_have_changed(size.width);
        }

        /// Only copying, looking up and sharing stay in the context menu:
        /// no "Open Link" (inside the view), no new windows, no downloads,
        /// no reload, no inspector.
        #[unsafe(method(willOpenMenu:withEvent:))]
        fn will_open_menu(&self, menu: &NSMenu, event: &NSEvent) {
            // SAFETY: forwarding the same message to WKWebView.
            unsafe {
                let _: () = msg_send![super(self), willOpenMenu: menu, withEvent: event];
            }
            filter_menu(menu);
        }
    }
);

impl RomailWebView {
    fn width_may_have_changed(&self, width: f64) {
        let ivars = self.ivars();
        if !ivars.loaded.get() || width < 1. || (width - ivars.measured_width.get()).abs() < 0.5 {
            return;
        }
        ivars.measured_width.set(width);
        let generation = ivars.generation.get() + 1;
        ivars.generation.set(generation);
        let mtm = self.mtm();
        let weak = MainThreadBound::new(Weak::from(self), mtm);
        crate::main_thread::on_main_after(REMEASURE_DELAY, move |mtm| {
            let Some(view) = weak.get(mtm).load() else {
                return;
            };
            if view.ivars().generation.get() != generation {
                return;
            }
            // Fit from scratch: fluid mail may now fit at full size.
            view.set_zoom(1.);
            view.measure(generation, 0);
        });
    }

    fn set_zoom(&self, zoom: f64) {
        if (self.ivars().zoom.get() - zoom).abs() < f64::EPSILON {
            return;
        }
        self.ivars().zoom.set(zoom);
        // `pageZoom` is macOS 11+.
        if self.respondsToSelector(sel!(setPageZoom:)) {
            // SAFETY: the selector exists; a plain CGFloat setter.
            unsafe { self.setPageZoom(zoom) };
        }
    }

    /// Measure the content, zoom it to fit if it is wider than the view,
    /// and report its height.
    fn measure(&self, generation: u64, round: u8) {
        let weak = Weak::from(self);
        let block = RcBlock::new(move |result: *mut AnyObject, error: *mut NSError| {
            let Some(view) = weak.load() else {
                return;
            };
            // SAFETY: WebKit passes an autoreleased error or nil.
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::debug!(error = %error.localizedDescription(), "measuring a full-HTML message failed");
            }
            if view.ivars().generation.get() != generation {
                return;
            }
            // SAFETY: WebKit passes an autoreleased result object or nil.
            let text = unsafe { result.as_ref() }
                .and_then(|object| object.downcast_ref::<NSString>())
                .map(|text| text.to_string());
            tracing::debug!(?text, round, "full-HTML measurement");
            let Some(measurement) = text.as_deref().and_then(policy::parse_measurement) else {
                return;
            };
            match policy::fit_step(measurement, view.ivars().zoom.get()) {
                FitStep::Zoom(zoom) if round < MAX_FIT_ROUNDS => {
                    view.set_zoom(zoom);
                    view.measure(generation, round + 1);
                }
                FitStep::Zoom(_) => {
                    let zoom = view.ivars().zoom.get();
                    let height = (measurement.height * zoom)
                        .ceil()
                        .clamp(1., policy::MAX_HEIGHT);
                    emit(&view.ivars().sink, WebViewEvent::ContentHeight(height));
                }
                FitStep::Height(height) => {
                    emit(&view.ivars().sink, WebViewEvent::ContentHeight(height));
                }
            }
        });
        // SAFETY: a constant script; the completion block lives as long as
        // WebKit keeps it (RcBlock is copied to the heap).
        unsafe {
            self.evaluateJavaScript_completionHandler(
                &NSString::from_str(MEASURE_SCRIPT),
                Some(&block),
            );
        }
    }

    fn loaded(&self) {
        let ivars = self.ivars();
        tracing::debug!(width = self.frame().size.width, "full-HTML message loaded");
        ivars.loaded.set(true);
        let width = self.frame().size.width;
        ivars.measured_width.set(width);
        let generation = ivars.generation.get() + 1;
        ivars.generation.set(generation);
        if width >= 1. {
            self.measure(generation, 0);
        }
        // Otherwise the first real frame (`setFrameSize:`) measures.
    }
}

/// Remove every context-menu item but the harmless ones
/// ([`policy::tidy_separators`]).
fn filter_menu(menu: &NSMenu) {
    let items: Vec<Retained<NSMenuItem>> = menu.itemArray().iter().collect();
    let identifiers: Vec<Option<String>> = items
        .iter()
        .map(|item| {
            if item.isSeparatorItem() {
                None
            } else {
                // An item without an identifier is unknown: dropped.
                Some(
                    item.identifier()
                        .map(|identifier| identifier.to_string())
                        .unwrap_or_default(),
                )
            }
        })
        .collect();
    let borrowed: Vec<Option<&str>> = identifiers.iter().map(Option::as_deref).collect();
    let keep = policy::tidy_separators(&borrowed);
    for (index, item) in items.iter().enumerate().rev() {
        if !keep[index] {
            menu.removeItem(item);
        }
    }
}

struct DelegateIvars {
    sink: RefCell<Option<Sink>>,
    /// The app's own load has been allowed (nothing else ever is).
    initial_load_allowed: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RomailMailWebViewNavigation"]
    #[ivars = DelegateIvars]
    struct NavigationDelegate;

    unsafe impl NSObjectProtocol for NavigationDelegate {}

    unsafe impl WKNavigationDelegate for NavigationDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(
            &self,
            _web_view: &WKWebView,
            action: &WKNavigationAction,
            decision_handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // SAFETY: plain property reads of a live navigation action.
            let (url, kind, main_frame) = unsafe {
                let url = action
                    .request()
                    .URL()
                    .and_then(|url| url.absoluteString())
                    .map(|url| url.to_string())
                    .unwrap_or_default();
                let kind = NavigationKind::from_raw(action.navigationType().0);
                let main_frame = action
                    .targetFrame()
                    .is_some_and(|frame| frame.isMainFrame());
                (url, kind, main_frame)
            };
            let ivars = self.ivars();
            let decision = policy::decide_navigation(NavigationRequest {
                url: &url,
                kind,
                main_frame,
                initial_load_allowed: ivars.initial_load_allowed.get(),
            });
            tracing::debug!(?kind, main_frame, ?decision, "full-HTML navigation");
            match decision {
                NavigationDecision::AllowInitialLoad => {
                    ivars.initial_load_allowed.set(true);
                    decision_handler.call((WKNavigationActionPolicy::Allow,));
                }
                NavigationDecision::Cancel => {
                    decision_handler.call((WKNavigationActionPolicy::Cancel,));
                }
                NavigationDecision::CancelAndOpen(url) => {
                    decision_handler.call((WKNavigationActionPolicy::Cancel,));
                    emit(&ivars.sink, WebViewEvent::OpenLink(url));
                }
            }
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, web_view: &WKWebView, _navigation: Option<&WKNavigation>) {
            if let Some(view) = web_view.downcast_ref::<RomailWebView>() {
                view.loaded();
            }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.failed_load(web_view, error);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.failed_load(web_view, error);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn process_terminated(&self, _web_view: &WKWebView) {
            emit(
                &self.ivars().sink,
                WebViewEvent::Failed("the web content process ended".into()),
            );
        }
    }
);

impl NavigationDelegate {
    /// Only the message's own load can fail in a way that matters; the
    /// navigations this delegate cancels report failures too.
    fn failed_load(&self, web_view: &WKWebView, error: &NSError) {
        let loaded = web_view
            .downcast_ref::<RomailWebView>()
            .is_some_and(|view| view.ivars().loaded.get());
        if !loaded {
            emit(
                &self.ivars().sink,
                WebViewEvent::Failed(error.localizedDescription().to_string()),
            );
        }
    }
}

/// A locked-down `WKWebView` showing one message's HTML.
///
/// Embed [`MailWebView::ns_view`] with GPUI's `NativeView`; GPUI owns its
/// frame and visibility from then on. Dropping this stops the page and
/// disconnects every callback (the view itself goes when GPUI's handle
/// goes too).
pub struct MailWebView {
    view: Retained<RomailWebView>,
    delegate: Retained<NavigationDelegate>,
}

impl MailWebView {
    /// Create the view and start loading `document` (a complete HTML
    /// document, already carrying its Content-Security-Policy) with no base
    /// URL. `scroll_target` is the window's GPUI view: vertical scrolling
    /// over the message is handed to it. `on_event` is called on the main
    /// thread, from inside AppKit callbacks. `None` off the main thread.
    pub fn new(
        document: &str,
        scroll_target: Option<NonNull<c_void>>,
        on_event: impl Fn(WebViewEvent) + 'static,
    ) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let sink: Sink = Rc::new(on_event);
        // SAFETY: configuring a fresh configuration and view on the main
        // thread with WebKit's documented setters.
        unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            // Nothing (cookies, storage, cache) survives this message.
            config.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
            // The message's scripts never run. (The app's measuring script
            // runs in its own world and is unaffected.)
            let webpage = config.defaultWebpagePreferences();
            if webpage.respondsToSelector(sel!(setAllowsContentJavaScript:)) {
                webpage.setAllowsContentJavaScript(false);
            } else {
                #[allow(deprecated)]
                config.preferences().setJavaScriptEnabled(false);
            }
            config
                .preferences()
                .setJavaScriptCanOpenWindowsAutomatically(false);
            config.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::All);
            config.setAllowsAirPlayForMediaPlayback(false);
            // Show the message once laid out, not piece by piece.
            config.setSuppressesIncrementalRendering(true);

            let view = RomailWebView::alloc(mtm).set_ivars(ViewIvars {
                sink: RefCell::new(Some(sink.clone())),
                scroll_target: RefCell::new(scroll_target.map(|target| {
                    // SAFETY (caller): `scroll_target` is the window's live
                    // GPUI NSView.
                    let target: &NSView = target.cast::<NSView>().as_ref();
                    Weak::from(target)
                })),
                loaded: Cell::new(false),
                measured_width: Cell::new(0.),
                generation: Cell::new(0),
                zoom: Cell::new(1.),
            });
            let frame = NSRect::new(NSPoint::new(0., 0.), NSSize::new(1., 1.));
            let view: Retained<RomailWebView> =
                msg_send![super(view), initWithFrame: frame, configuration: &*config];

            let delegate = NavigationDelegate::alloc(mtm).set_ivars(DelegateIvars {
                sink: RefCell::new(Some(sink)),
                initial_load_allowed: Cell::new(false),
            });
            let delegate: Retained<NavigationDelegate> = msg_send![super(delegate), init];
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));

            view.setAllowsBackForwardNavigationGestures(false);
            view.setAllowsMagnification(false);
            // Force Touch previews would load the link inside a preview.
            view.setAllowsLinkPreview(false);
            // Dropping a file must not even try to open it.
            view.unregisterDraggedTypes();
            // Mail designed for a white page stays on one in Dark Mode
            // (`prefers-color-scheme: light`); never inverted.
            if let Some(light) = NSAppearance::appearanceNamed(NSAppearanceNameAqua) {
                let _: () = msg_send![&*view, setAppearance: &*light];
            }
            if view.respondsToSelector(sel!(setUnderPageBackgroundColor:)) {
                view.setUnderPageBackgroundColor(Some(&NSColor::whiteColor()));
            }
            let _ = view.loadHTMLString_baseURL(&NSString::from_str(document), None);
            Some(Self { view, delegate })
        }
    }

    /// The `NSView` to hand to GPUI's `NativeView::new`.
    pub fn ns_view(&self) -> NonNull<c_void> {
        NonNull::from(&*self.view).cast()
    }
}

impl Drop for MailWebView {
    fn drop(&mut self) {
        self.view.ivars().sink.borrow_mut().take();
        self.view.ivars().scroll_target.borrow_mut().take();
        self.delegate.ivars().sink.borrow_mut().take();
        // SAFETY: main-thread calls on a live view.
        unsafe {
            self.view.stopLoading();
            self.view.setNavigationDelegate(None);
        }
    }
}
