use futures::executor::block_on;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use synche::http::sign_in::open_from_service;
use synche::net::messages::Close;
use synche::net::session_types::CloseSignal;
use synche::supervisor::{Status, Tone, TrayView, plural};
use synche::util::sync::MutexExt;
use tokio::sync::watch;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MARK: &[u8] = include_bytes!("../assets/tray.png");
const JADE: [u8; 3] = [0x0E, 0x9F, 0x6E];
const GRAY: [u8; 3] = [0x85, 0x85, 0x8D];
const VIOLET: [u8; 3] = [0x8B, 0x5C, 0xF6];
const CRIMSON: [u8; 3] = [0xE1, 0x1D, 0x48];
const DOT_CENTER: f32 = 48.0;
const DOT_RADIUS: f32 = 14.0;
const DOT_GAP: f32 = 5.0;
const ROWS_AT: usize = 1;

const OPEN: &str = "open";
const QUIT: &str = "quit";

type Views = watch::Receiver<Option<TrayView>>;

pub use platform::CLOSE_TIMEOUT;

pub fn run(mut views: Views, quit: CloseSignal) {
    let Some(first) = next(&mut views) else {
        return;
    };
    let url = Arc::new(Mutex::new(first.url.clone()));
    let pages = url.clone();
    let menu_quit = quit.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        match event.id.as_ref() {
            QUIT => menu_quit.signal(Close::Shutdown),
            OPEN => open(pages.locked().clone()),
            page => open(format!("{}/#{page}", pages.locked())),
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
            && !platform::MENU_ON_CLICK
        {
            open(url.locked().clone());
        }
    }));
    platform::run(first, views, quit);
}

fn next(views: &mut Views) -> Option<TrayView> {
    block_on(views.changed()).ok()?;
    views.borrow_and_update().clone()
}

fn open(url: String) {
    std::thread::spawn(move || {
        if let Err(e) = open_from_service(&url) {
            tracing::warn!("could not open {url} from the tray icon: {e}");
        }
    });
}

struct Tray {
    icon: TrayIcon,
    menu: Menu,
    text: MenuItem,
    rows: [MenuItem; 3],
    visible: usize,
    look: Look,
    stale: bool,
}

impl Tray {
    fn try_new(view: &TrayView) -> Option<Self> {
        Self::new(view)
            .inspect_err(|e| tracing::warn!("no tray icon: {e}"))
            .ok()
    }

    fn new(view: &TrayView) -> Result<Self, Box<dyn std::error::Error>> {
        let text = MenuItem::new(&view.status.text, false, None);
        let rows =
            ["devices", "folders", "conflicts"].map(|page| MenuItem::with_id(page, "", true, None));
        let menu = Menu::new();
        menu.append_items(&[
            &text,
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(OPEN, "Open Synche", true, None),
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(QUIT, "Quit Synche", true, None),
        ])?;
        let look = Look::of(&view.status);
        let builder = TrayIconBuilder::new()
            .with_id("synche")
            .with_title(platform::TITLE)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(platform::MENU_ON_CLICK);
        let icon = platform::first_icon(builder, look.icon()?).build()?;
        let mut tray = Self {
            icon,
            menu,
            text,
            rows,
            visible: 0,
            look,
            stale: false,
        };
        tray.stale = tray.fill(&view.status).is_err();
        Ok(tray)
    }

    fn show(&mut self, view: &TrayView) {
        let filled = self.fill(&view.status);
        if let Err(e) = &filled
            && !self.stale
        {
            tracing::warn!("could not update the tray icon: {e}");
        }
        self.stale = filled.is_err();
    }

    fn fill(&mut self, status: &Status) -> Result<(), Box<dyn std::error::Error>> {
        let attention = attention(status);
        self.text.set_text(&status.text);
        for row in self.rows.iter().filter(|row| self.has(row)) {
            self.menu.remove(row)?;
        }
        self.visible = 0;
        for (row, text) in self.rows.iter().zip(&attention) {
            if let Some(text) = text {
                row.set_text(text);
                self.menu.insert(row, ROWS_AT + self.visible)?;
                self.visible += 1;
            }
        }
        let look = Look::of(status);
        if look != self.look {
            platform::set_icon(&self.icon, look.icon()?)?;
            self.look = look;
        }
        let lines: Vec<String> = std::iter::once(platform::tooltip(&status.text))
            .chain(attention.into_iter().flatten())
            .collect();
        self.icon.set_tooltip(Some(lines.join("\n")))?;
        Ok(())
    }

    fn has(&self, row: &MenuItem) -> bool {
        self.menu.items().iter().any(|item| item.id() == row.id())
    }
}

fn attention(status: &Status) -> [Option<String>; 3] {
    let row = |count: usize, word| (count > 0).then(|| plural(count as u64, word));
    [
        row(status.requests, "pairing request"),
        row(status.offers, "offered folder"),
        row(status.conflicts, "conflict"),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Look {
    mark: [u8; 3],
    dot: Option<[u8; 3]>,
}

impl Look {
    fn of(status: &Status) -> Self {
        let dot = if status.tone == Tone::Danger {
            Some(CRIMSON)
        } else if status.conflicts > 0 {
            Some(VIOLET)
        } else {
            (status.requests + status.offers > 0).then_some(JADE)
        };
        let mark = match status.tone {
            Tone::Muted => GRAY,
            Tone::Sync | Tone::Danger => JADE,
        };
        Self { mark, dot }
    }

    fn icon(self) -> Result<Icon, Box<dyn std::error::Error>> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(MARK)).read_info()?;
        let (width, height) = (reader.info().width, reader.info().height);
        let mut pixels = vec![0; (width * height * 4) as usize];
        reader.next_frame(&mut pixels)?;
        for (at, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[..3].copy_from_slice(&self.mark);
            let Some(color) = self.dot else {
                continue;
            };
            let x = (at as u32 % width) as f32 + 0.5 - DOT_CENTER;
            let y = (at as u32 / width) as f32 + 0.5 - DOT_CENTER;
            let distance = x.hypot(y);
            let outside = (distance - DOT_RADIUS - DOT_GAP + 0.5).clamp(0.0, 1.0);
            pixel[3] = (f32::from(pixel[3]) * outside) as u8;
            let inside = (DOT_RADIUS - distance + 0.5).clamp(0.0, 1.0);
            if inside > 0.0 {
                pixel[..3].copy_from_slice(&color);
                pixel[3] = (255.0 * inside) as u8;
            }
        }
        Ok(Icon::from_rgba(pixels, width, height)?)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    pub const MENU_ON_CLICK: bool = false;
    pub const TITLE: &str = "Synche";
    pub const CLOSE_TIMEOUT: Duration = Duration::ZERO;

    pub fn tooltip(text: &str) -> String {
        text.to_string()
    }

    pub fn run(first: TrayView, mut views: Views, _quit: CloseSignal) {
        let Some(mut tray) = Tray::try_new(&first) else {
            return;
        };
        while let Some(view) = next(&mut views) {
            tray.show(&view);
        }
    }

    pub fn first_icon(builder: TrayIconBuilder, icon: Icon) -> TrayIconBuilder {
        builder.with_icon(icon)
    }

    pub fn set_icon(tray: &TrayIcon, icon: Icon) -> tray_icon::Result<()> {
        tray.set_icon(Some(icon))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, KillTimer, MSG, PostThreadMessageW, SetTimer,
        TranslateMessage, WM_APP, WM_TIMER,
    };

    pub const MENU_ON_CLICK: bool = false;
    pub const TITLE: &str = "Synche";
    pub const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
    const RETRY_MS: u32 = 5000;

    pub fn tooltip(text: &str) -> String {
        format!("Synche: {text}")
    }

    pub fn run(first: TrayView, mut views: Views, _quit: CloseSignal) {
        let Some(mut tray) = Tray::try_new(&first) else {
            return;
        };
        let thread = unsafe { GetCurrentThreadId() };
        let mut changes = views.clone();
        std::thread::spawn(move || {
            loop {
                let open = next(&mut changes).is_some();
                unsafe { PostThreadMessageW(thread, WM_APP, 0, 0) };
                if !open {
                    return;
                }
            }
        });
        let mut message = MSG::default();
        let mut shown = first;
        let mut retry = 0;
        while let Ok(changed) = views.has_changed() {
            let update = if changed {
                views.borrow_and_update().clone()
            } else {
                None
            };
            if let Some(view) = update {
                shown = view;
                tray.show(&shown);
            }
            if tray.stale
                && message.message == WM_TIMER
                && message.wParam == retry
                && let Some(added) = Tray::try_new(&shown)
            {
                tray = added;
            }
            if tray.stale && retry == 0 {
                tracing::warn!("the taskbar did not take the tray icon; trying again");
                retry = unsafe { SetTimer(std::ptr::null_mut(), 0, RETRY_MS, None) };
            } else if !tray.stale && retry != 0 {
                unsafe { KillTimer(std::ptr::null_mut(), retry) };
                retry = 0;
            }
            unsafe {
                if GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) <= 0 {
                    return;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    pub fn first_icon(builder: TrayIconBuilder, icon: Icon) -> TrayIconBuilder {
        builder.with_icon(icon)
    }

    pub fn set_icon(tray: &TrayIcon, icon: Icon) -> tray_icon::Result<()> {
        tray.set_icon(Some(icon))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
        NSApplicationTerminateReply,
    };
    use objc2_core_graphics::CGSessionCopyCurrentDictionary;
    use objc2_foundation::{
        NSActivityOptions, NSObject, NSObjectProtocol, NSProcessInfo, NSString,
    };
    use std::cell::RefCell;

    pub const MENU_ON_CLICK: bool = true;
    pub const TITLE: &str = "";
    pub const CLOSE_TIMEOUT: Duration = Duration::ZERO;

    thread_local! {
        static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = CloseSignal]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl NSApplicationDelegate for Delegate {
            #[unsafe(method(applicationShouldTerminate:))]
            fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
                self.ivars().signal(Close::Shutdown);
                NSApplicationTerminateReply::TerminateLater
            }
        }
    );

    impl Delegate {
        fn new(quit: CloseSignal, main_thread: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(main_thread).set_ivars(quit);
            unsafe { msg_send![super(this), init] }
        }
    }

    pub fn tooltip(text: &str) -> String {
        format!("Synche: {text}")
    }

    pub fn run(first: TrayView, mut views: Views, quit: CloseSignal) {
        let Some(main_thread) = MainThreadMarker::new() else {
            return;
        };
        if CGSessionCopyCurrentDictionary().is_none() {
            tracing::info!("no tray icon: there is no desktop session");
            return;
        }
        let _awake = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("Syncing folders"),
        );
        let app = NSApplication::sharedApplication(main_thread);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let delegate = Delegate::new(quit, main_thread);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let queue = DispatchQueue::main();
        queue.exec_async(move || TRAY.set(Tray::try_new(&first)));
        std::thread::spawn(move || {
            while let Some(view) = next(&mut views) {
                queue.exec_async(move || {
                    TRAY.with_borrow_mut(|tray| {
                        if let Some(tray) = tray {
                            tray.show(&view);
                        }
                    });
                });
            }
        });
        app.run();
    }

    pub fn first_icon(builder: TrayIconBuilder, icon: Icon) -> TrayIconBuilder {
        builder.with_icon_templated(icon)
    }

    pub fn set_icon(tray: &TrayIcon, icon: Icon) -> tray_icon::Result<()> {
        tray.set_icon_templated(Some(icon))
    }
}
