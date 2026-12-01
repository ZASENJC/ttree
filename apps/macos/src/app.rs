use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, Sel};
use objc2::{define_class, msg_send, sel, AllocAnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventModifierFlags, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSTextView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindow, NSWindowButton, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize,
    NSString, NSTimer,
};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use ttree_core::{WINDOW_MAX_HEIGHT, WINDOW_MAX_WIDTH, WINDOW_MIN_HEIGHT, WINDOW_MIN_WIDTH};
use ttree_storage::{HistoryStore, SettingsStore};

use crate::state::{ActionTag, AppController, TabMode, UiEvent, UiEventSender};

const FAST_POLL_INTERVAL_SECS: f64 = 0.025;
const IDLE_POLL_INTERVAL_SECS: f64 = 1.0;

static MAIN_WAKE_PENDING: AtomicBool = AtomicBool::new(false);

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// 将事件排空投递到 GCD 主队列，确保即使应用处于隐藏或 App Nap 状态，
/// `UiEvent::OcrCompleted` 与全局快捷键也能在毫秒级唤醒主线程而无需等待 `NSTimer`。
pub fn wake_main_queue() {
    if MAIN_WAKE_PENDING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        unsafe {
            dispatch_async_f(
                std::ptr::addr_of!(_dispatch_main_q),
                std::ptr::null_mut(),
                drain_events_on_main,
            );
        }
    }
}

extern "C" fn drain_events_on_main(_context: *mut c_void) {
    MAIN_WAKE_PENDING.store(false, Ordering::SeqCst);
    let mut need_retry = false;
    UI_CTX.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut() {
            if let Some(ctx) = borrow.as_mut() {
                drain_pending_events(ctx);
                sync_poll_timer_cadence(ctx);
            }
        } else {
            need_retry = true;
        }
    });
    if need_retry {
        wake_main_queue();
    }
}

struct GlobalUiContext {
    ctrl: AppController,
    startup_ocr_at: Option<std::time::Instant>,
    hk_rx: UnboundedReceiver<GlobalHotKeyEvent>,
    ui_rx: UnboundedReceiver<UiEvent>,
    dispatcher: Retained<ActionDispatcher>,
    poll_timer: Option<Retained<NSTimer>>,
    poll_fast_mode: bool,
    _status_item: Retained<NSStatusItem>,
}

thread_local! {
    static UI_CTX: RefCell<Option<GlobalUiContext>> = const { RefCell::new(None) };
}

fn with_ctx<F: FnOnce(&mut GlobalUiContext)>(f: F) {
    UI_CTX.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut() {
            if let Some(ctx) = borrow.as_mut() {
                f(ctx);
                sync_poll_timer_cadence(ctx);
            }
        }
    });
}

fn drain_pending_events(ctx: &mut GlobalUiContext) {
    while let Ok(hk_ev) = ctx.hk_rx.try_recv() {
        if !ctx.ctrl.recording_shortcut && hk_ev.state == HotKeyState::Pressed {
            if let Some(action) = ctx.ctrl.parsed_shortcuts.action_for_id(hk_ev.id) {
                ctx.ctrl.handle_hotkey_action(action);
            }
        }
    }
    while let Ok(ui_ev) = ctx.ui_rx.try_recv() {
        ctx.ctrl.handle_ui_event(ui_ev);
    }
}

fn schedule_poll_timer(dispatcher: &ActionDispatcher, fast: bool) -> Retained<NSTimer> {
    let interval = if fast {
        FAST_POLL_INTERVAL_SECS
    } else {
        IDLE_POLL_INTERVAL_SECS
    };
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
            interval,
            dispatcher,
            sel!(handleTimer:),
            None,
            true,
        );
        let run_loop = NSRunLoop::mainRunLoop();
        run_loop.addTimer_forMode(&timer, NSRunLoopCommonModes);
        timer
    }
}

fn sync_poll_timer_cadence(ctx: &mut GlobalUiContext) {
    let want_fast = ctx.ctrl.window.isVisible() || ctx.startup_ocr_at.is_some();
    if ctx.poll_timer.is_none() || ctx.poll_fast_mode != want_fast {
        if let Some(old) = ctx.poll_timer.take() {
            old.invalidate();
        }
        ctx.poll_timer = Some(schedule_poll_timer(&ctx.dispatcher, want_fast));
        ctx.poll_fast_mode = want_fast;
    }
}

pub fn on_splitter_drag(splitter_id: u8, delta_down: f64) {
    with_ctx(|ctx| ctx.ctrl.on_splitter_drag(splitter_id, delta_down));
}

pub fn on_shortcut_recording(recording: bool) {
    with_ctx(|ctx| ctx.ctrl.set_shortcut_recording(recording));
}

pub fn on_splitter_drag_end() {
    with_ctx(|ctx| ctx.ctrl.on_splitter_drag_end());
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TTreeActionDispatcher"]
    pub struct ActionDispatcher;

    unsafe impl NSObjectProtocol for ActionDispatcher {}

    impl ActionDispatcher {
        #[unsafe(method(handleControl:))]
        fn handle_control(&self, sender: &AnyObject) {
            let raw_tag: isize = unsafe { msg_send![sender, tag] };
            if let Some(tag) = ActionTag::from_raw(raw_tag) {
                with_ctx(|ctx| ctx.ctrl.on_action(tag));
            }
        }

        #[unsafe(method(handleTimer:))]
        fn handle_timer(&self, _timer: &AnyObject) {
            with_ctx(|ctx| {
                let recording = crate::shortcut_recorder::is_recording(&ctx.ctrl.window);
                ctx.ctrl.set_shortcut_recording(recording);
                drain_pending_events(ctx);
                if ctx.startup_ocr_at.is_some_and(|at| std::time::Instant::now() >= at) {
                    ctx.startup_ocr_at = None;
                    ctx.ctrl.trigger_ocr();
                }
                ctx.ctrl.poll_tick();
            });
        }

        #[unsafe(method(textView:doCommandBySelector:))]
        fn text_view_do_command(&self, _text_view: &NSTextView, command: Sel) -> Bool {
            if command == sel!(cancelOperation:) {
                with_ctx(|ctx| ctx.ctrl.on_action(ActionTag::HideOrEscape));
                return Bool::YES;
            }
            if command == sel!(insertNewline:) {
                let flags = NSEvent::modifierFlags_class();
                if flags.contains(NSEventModifierFlags::Shift) {
                    return Bool::NO;
                }
                with_ctx(|ctx| match ctx.ctrl.active_tab {
                    TabMode::Translate => ctx.ctrl.start_translation(),
                    TabMode::Chat => ctx.ctrl.send_chat_from_input(),
                    TabMode::Settings => {}
                });
                return Bool::YES;
            }
            Bool::NO
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &AnyObject) {
            with_ctx(|ctx| ctx.ctrl.on_window_did_resign_key());
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &AnyObject) {
            with_ctx(|ctx| ctx.ctrl.on_window_did_resize());
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &AnyObject) {
            with_ctx(|ctx| ctx.ctrl.on_window_did_move());
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn app_should_handle_reopen(&self, _app: &AnyObject, _has_visible: Bool) -> Bool {
            with_ctx(|ctx| {
                ctx.ctrl.switch_tab(TabMode::Translate);
                ctx.ctrl.show_and_focus_window();
            });
            Bool::YES
        }
    }
);

impl ActionDispatcher {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![mtm.alloc::<Self>(), init] }
    }
}

pub fn run() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("初始化 Tokio 异步运行时失败");

    let mtm = MainThreadMarker::new().expect("必须在 macOS 主线程启动 AppKit UI");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let dispatcher = ActionDispatcher::new(mtm);
    unsafe {
        let _: () = msg_send![&*app, setDelegate: Some(&*dispatcher)];
    }

    install_standard_main_menu(mtm, &app);

    let settings = Arc::new(SettingsStore::open_default());
    let history = Arc::new(HistoryStore::open_default());
    let hotkey_mgr = GlobalHotKeyManager::new().expect("初始化全局快捷键管理器失败");

    let pane_layout = settings.pane_layout();
    let ai_enabled = settings.ai_translation_for_request().enabled;
    let win_w = pane_layout.width;
    let win_h = pane_layout.translate_window_height(ai_enabled);
    let appearance = settings.appearance();
    let (window, effect_view) =
        build_main_window(mtm, win_w, win_h, appearance.panel_opacity, &dispatcher);

    let status_item = build_status_bar_item(mtm, &dispatcher);
    let (ui_tx_raw, ui_rx) = mpsc::unbounded_channel();
    let ui_tx = UiEventSender::new(ui_tx_raw, wake_main_queue);
    let (hk_tx, hk_rx) = mpsc::unbounded_channel();
    GlobalHotKeyEvent::set_event_handler(Some(move |ev| {
        let _ = hk_tx.send(ev);
        wake_main_queue();
    }));

    let mut ctrl = AppController::build(
        mtm,
        rt.handle().clone(),
        ui_tx,
        settings,
        history,
        hotkey_mgr,
        window,
        effect_view,
        &dispatcher,
    );

    if std::env::args().any(|a| a == "--show") {
        ctrl.show_and_focus_window();
    }

    let startup_ocr = std::env::args().any(|arg| arg == "--ocr");
    let startup_ocr_at = startup_ocr
        .then(|| std::time::Instant::now() + std::time::Duration::from_millis(800));
    let initial_fast = ctrl.window.isVisible() || startup_ocr_at.is_some();
    let initial_timer = schedule_poll_timer(&dispatcher, initial_fast);

    UI_CTX.with(|cell| {
        *cell.borrow_mut() = Some(GlobalUiContext {
            ctrl,
            startup_ocr_at,
            hk_rx,
            ui_rx,
            dispatcher: dispatcher.clone(),
            poll_timer: Some(initial_timer),
            poll_fast_mode: initial_fast,
            _status_item: status_item,
        });
    });

    if !startup_ocr {
        rt.spawn(async {
            // 启动 1.5 秒后在后台预热 Apple Vision，避免首次截图或系统清理 E5RT 缓存后阻塞 15~30 秒。
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let _ = tokio::task::spawn_blocking(ttree_ocr::warmup_background).await;
        });
    }

    app.run();
}

fn build_main_window(
    mtm: MainThreadMarker,
    width: f64,
    height: f64,
    opacity: f64,
    dispatcher: &ActionDispatcher,
) -> (Retained<NSWindow>, Retained<NSVisualEffectView>) {
    unsafe {
        let frame = NSRect::new(NSPoint::new(240.0, 240.0), NSSize::new(width, height));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setTitle(&NSString::from_str("TTREE"));
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        window.setTitlebarAppearsTransparent(true);
        window.setMovableByWindowBackground(true);
        window.setReleasedWhenClosed(false);
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setAlphaValue(opacity);
        window.setMinSize(NSSize::new(WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT));
        window.setMaxSize(NSSize::new(WINDOW_MAX_WIDTH, WINDOW_MAX_HEIGHT));

        for btn_kind in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(btn) = window.standardWindowButton(btn_kind) {
                btn.setHidden(true);
            }
        }

        let _: () = msg_send![&*window, setDelegate: Some(dispatcher)];

        let effect_view = NSVisualEffectView::initWithFrame(mtm.alloc(), frame);
        effect_view.setMaterial(NSVisualEffectMaterial::Popover);
        effect_view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        effect_view.setState(NSVisualEffectState::Active);

        window.setContentView(Some(&effect_view));
        (window, effect_view)
    }
}

fn build_status_bar_item(
    mtm: MainThreadMarker,
    dispatcher: &ActionDispatcher,
) -> Retained<NSStatusItem> {
    unsafe {
        let status_bar = NSStatusBar::systemStatusBar();
        let item = status_bar.statusItemWithLength(-1.0);
        if let Some(btn) = item.button(mtm) {
            let data =
                NSData::with_bytes(include_bytes!("../../../assets/icons/status-template.png"));
            let image = NSImage::initWithData(NSImage::alloc(), &data)
                .expect("bundled status-bar glyph must decode");
            image.setSize(NSSize::new(18.0, 18.0));
            image.setTemplate(true);
            btn.setImage(Some(&image));
            btn.setTitle(&NSString::from_str(""));
            btn.setToolTip(Some(&NSString::from_str("TTREE")));
        }

        let menu = NSMenu::new(mtm);
        let action_sel = sel!(handleControl:);

        let add_item = |title: &str, tag: ActionTag, key: &str| {
            let mi = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                Some(action_sel),
                &NSString::from_str(key),
            );
            mi.setTag(tag as isize);
            mi.setTarget(Some(dispatcher));
            menu.addItem(&mi);
        };

        add_item("翻译窗口", ActionTag::TabTranslate, "");
        add_item("截图 OCR 翻译", ActionTag::TriggerOcr, "");
        add_item("AI 对话", ActionTag::TabChat, "");
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("偏好设置…", ActionTag::TabSettings, ",");
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("退出 TTREE", ActionTag::TrayQuit, "q");

        // 点击菜单项时如果窗口尚未显示则自动唤起（除了截图 OCR 与退出）
        item.setMenu(Some(&menu));
        item
    }
}

/// 为 Accessory 模式应用安装标准 Edit 菜单，使 NSTextView / NSTextField 原生支持 Cmd+C / V / X / A / Z。
fn install_standard_main_menu(mtm: MainThreadMarker, app: &NSApplication) {
    unsafe {
        let main_menu = NSMenu::new(mtm);

        // 1. App 子菜单
        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("TTREE"));
        let close_item = NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str("隐藏窗口"),
            Some(sel!(orderOut:)),
            &NSString::from_str("w"),
        );
        let quit_item = NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str("退出 TTREE"),
            Some(sel!(terminate:)),
            &NSString::from_str("q"),
        );
        app_menu.addItem(&close_item);
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        app_menu.addItem(&quit_item);
        app_item.setSubmenu(Some(&app_menu));
        main_menu.addItem(&app_item);

        // 2. Edit 子菜单 (支持 Cmd+Z / Cmd+X / Cmd+C / Cmd+V / Cmd+A)
        let edit_item = NSMenuItem::new(mtm);
        let edit_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("编辑"));

        let edit_entries: [(&str, Sel, &str); 5] = [
            ("撤销", sel!(undo:), "z"),
            ("剪切", sel!(cut:), "x"),
            ("复制", sel!(copy:), "c"),
            ("粘贴", sel!(paste:), "v"),
            ("全选", sel!(selectAll:), "a"),
        ];
        for (title, action, key) in edit_entries {
            let mi = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            );
            edit_menu.addItem(&mi);
        }
        edit_item.setSubmenu(Some(&edit_menu));
        main_menu.addItem(&edit_item);

        app.setMainMenu(Some(&main_menu));
    }
}
