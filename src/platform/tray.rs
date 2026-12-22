//! Значок в области уведомлений, как у оригинала: клик сворачивает и разворачивает окно,
//! правый клик — меню с управлением плеером.

use yamusic_core::config::log;
use super::sys::wide;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
};
use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "yamusic_rs_tray";
const WM_TRAY: u32 = WM_APP + 1;
/// Второй запуск просит уже работающий экземпляр показать окно.
const WM_WAKE: u32 = WM_APP + 2;
const RETRY_TIMER: usize = 1;
const RETRY_MS: u32 = 2000;
const RETRY_MAX: u32 = 30;

/// Медиаклавиши клавиатуры: id горячей клавиши и код клавиши.
const MEDIA_KEYS: [(i32, u16); 3] = [(1, VK_MEDIA_PLAY_PAUSE), (2, VK_MEDIA_NEXT_TRACK), (3, VK_MEDIA_PREV_TRACK)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Toggle,
    Show,
    PlayPause,
    Play,
    Pause,
    Seek(i64),
    Prev,
    Next,
    Updates,
    Terms,
    Recommendations,
    Support,
    Quit,
}

/// Что показать в меню: окно свёрнуто или спрятано, играет ли трек, есть ли соседние.
pub struct MenuState {
    pub minimized: bool,
    pub playing: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

struct Tray {
    hwnd: HWND,
    icon: HICON,
    taskbar_created: u32,
    /// Сколько раз подряд значок не добавился.
    failed: Cell<u32>,
    on_event: Rc<dyn Fn(Event)>,
    state: Box<dyn Fn() -> MenuState>,
}

#[derive(Default)]
struct Media {
    session: Option<crate::platform::smtc::Session>,
    keys_active: bool,
    retry_at: Option<std::time::Instant>,
}

impl Media {
    fn legacy_keys(&mut self, hwnd: HWND, active: bool) {
        if self.keys_active == active { return; }
        self.keys_active = active;
        for (id, vk) in MEDIA_KEYS {
            unsafe {
                if active {
                    if RegisterHotKey(hwnd, id, 0, vk as u32) == 0 {
                        yamusic_core::config::log(format!("RegisterHotKey({vk}): {}", std::io::Error::last_os_error()));
                    }
                } else {
                    UnregisterHotKey(hwnd, id);
                }
            }
        }
    }

    fn close(&mut self, hwnd: HWND) {
        self.session = None;
        self.retry_at = None;
        self.legacy_keys(hwnd, false);
    }

    fn update(&mut self, hwnd: HWND, state: &yamusic_core::player::Shared) {
        if state.status != yamusic_core::player::Status::Ready {
            self.close(hwnd);
            return;
        }
        if self.retry_at.is_some_and(|at| std::time::Instant::now() < at) { return; }
        match self.publish(hwnd, state) {
            Ok(()) => self.retry_at = None,
            Err(e) => {
                yamusic_core::config::log(format!("SMTC: {e}"));
                self.session = None;
                self.legacy_keys(hwnd, true);
                self.retry_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
            }
        }
    }

    fn publish(&mut self, hwnd: HWND, state: &yamusic_core::player::Shared) -> windows::core::Result<()> {
        let session = match self.session {
            Some(ref mut session) => session,
            None => {
                self.legacy_keys(hwnd, false);
                let session = crate::platform::smtc::Session::new(windows::Win32::Foundation::HWND(hwnd), emit)?;
                self.session.insert(session)
            }
        };
        session.update(state)
    }

}

thread_local! {
    static MEDIA: RefCell<Media> = RefCell::default();
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

fn load_icon() -> HICON {
    super::sys::app_icon(unsafe { GetSystemMetrics(SM_CXSMICON) })
}

fn notify_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    let tip = wide(env!("APP_NAME"));
    for (d, s) in nid.szTip.iter_mut().zip(tip.iter().take(127)) {
        *d = *s;
    }
    nid
}

impl Tray {
    fn add_icon(&self) {
        let nid = notify_data(self.hwnd, self.icon);
        unsafe {
            // У уже стоящего значка NIM_ADD возвращает ошибку.
            if Shell_NotifyIconW(NIM_ADD, &nid) != 0 || Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 {
                KillTimer(self.hwnd, RETRY_TIMER);
                if self.failed.replace(0) > 0 {
                    log("значок в трее добавлен");
                }
                return;
            }
            let failed = self.failed.get() + 1;
            self.failed.set(failed);
            if failed == 1 {
                log(format!("значок в трее не добавлен: {}", std::io::Error::last_os_error()));
            }
            if failed < RETRY_MAX {
                SetTimer(self.hwnd, RETRY_TIMER, RETRY_MS, None);
            } else {
                log(format!("значок в трее не добавлен и с {failed}-й попытки"));
                KillTimer(self.hwnd, RETRY_TIMER);
                self.failed.set(0);
            }
        }
    }
}

/// Принимать сообщение от проводника, когда приложение запущено от администратора.
fn allow_message(hwnd: HWND, msg: u32) {
    if unsafe { ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, null_mut()) } == 0 {
        log(format!("фильтр сообщений трея: {}", std::io::Error::last_os_error()));
    }
}

/// Создаёт значок. События приходят в основной поток через очередь Slint,
/// а не из оконной процедуры: так их обработка не вкладывается в цикл winit.
pub fn install(on_event: impl Fn(Event) + 'static, state: impl Fn() -> MenuState + 'static) {
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide(CLASS);
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, null_mut(), null_mut(), inst, null());
        if hwnd.is_null() {
            log(format!("окно трея: {}", std::io::Error::last_os_error()));
            return;
        }
        let icon = load_icon();
        let msg = wide("TaskbarCreated");
        let taskbar_created = RegisterWindowMessageW(msg.as_ptr());
        allow_message(hwnd, WM_TRAY);
        allow_message(hwnd, taskbar_created);
        let tray = Tray { hwnd, icon, taskbar_created, failed: Cell::new(0), on_event: Rc::new(on_event), state: Box::new(state) };
        tray.add_icon();
        TRAY.with(|t| *t.borrow_mut() = Some(tray));
    }
}

pub(crate) fn update_media(state: &yamusic_core::player::Shared) {
    if let Some(hwnd) = TRAY.with(|tray| tray.borrow().as_ref().map(|t| t.hwnd)) {
        MEDIA.with(|media| media.borrow_mut().update(hwnd, state));
    }
}

pub fn remove() {
    let Some(t) = TRAY.with(|t| t.borrow_mut().take()) else { return };
    MEDIA.with(|media| media.borrow_mut().close(t.hwnd));
    let nid = notify_data(t.hwnd, t.icon);
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyWindow(t.hwnd);
    }
}

/// Установлен ли значок в трее.
pub fn active() -> bool {
    TRAY.with(|t| t.borrow().is_some())
}

/// Для второго запуска: попросить работающий экземпляр показать окно.
pub fn wake_existing() -> bool {
    let class = wide(CLASS);
    unsafe {
        let h = FindWindowW(class.as_ptr(), null());
        if h.is_null() {
            return false;
        }
        PostMessageW(h, WM_WAKE, 0, 0);
        // Иначе Windows не даст чужому окну выйти на передний план.
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX);
        true
    }
}

pub fn emit(e: Event) {
    let _ = slint::invoke_from_event_loop(move || {
        let f = TRAY.with(|t| t.borrow().as_ref().map(|t| t.on_event.clone()));
        if let Some(f) = f {
            f(e);
        }
    });
}

fn show_menu(hwnd: HWND) {
    let Some(s) = TRAY.with(|t| t.borrow().as_ref().map(|t| (t.state)())) else { return };
    let tr = crate::i18n::tr;
    unsafe {
        let menu = CreatePopupMenu();
        let about = CreatePopupMenu();
        let add = |m: HMENU, id: usize, text: &str, enabled: bool| {
            let w = wide(text);
            AppendMenuW(m, MF_STRING | if enabled { MF_ENABLED } else { MF_GRAYED }, id, w.as_ptr());
        };
        let sep = |m: HMENU| {
            AppendMenuW(m, MF_SEPARATOR, 0, null());
        };
        add(menu, 1, &tr(if s.minimized { "Развернуть" } else { "Свернуть" }), true);
        add(menu, 2, &tr("Проверить обновления"), true);
        sep(menu);
        add(menu, 3, &tr(if s.playing { "Пауза" } else { "Воспроизведение" }), true);
        add(menu, 4, &tr("Предыдущая песня"), s.can_prev);
        add(menu, 5, &tr("Следующая песня"), s.can_next);
        sep(menu);
        add(about, 6, &tr("Пользовательское соглашение"), true);
        add(about, 7, &tr("Правила рекомендаций"), true);
        add(about, 8, &tr("Чат с поддержкой"), true);
        let w = wide(&tr("О приложении"));
        AppendMenuW(menu, MF_POPUP, about as usize, w.as_ptr());
        sep(menu);
        add(menu, 9, &tr("Закрыть приложение"), true);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Без этого меню не закрывается кликом мимо.
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        let e = match cmd {
            1 => Event::Toggle,
            2 => Event::Updates,
            3 => Event::PlayPause,
            4 => Event::Prev,
            5 => Event::Next,
            6 => Event::Terms,
            7 => Event::Recommendations,
            8 => Event::Support,
            9 => Event::Quit,
            _ => return,
        };
        emit(e);
    }
}

fn add_again() {
    TRAY.with(|t| {
        if let Ok(t) = t.try_borrow() {
            t.iter().for_each(Tray::add_icon);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lp as u32 {
                WM_LBUTTONUP => emit(Event::Toggle),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            match wp {
                1 => emit(Event::PlayPause),
                2 => emit(Event::Next),
                3 => emit(Event::Prev),
                _ => {}
            }
            0
        }
        WM_WAKE => {
            emit(Event::Show);
            0
        }
        WM_TIMER if wp == RETRY_TIMER => {
            add_again();
            0
        }
        _ => {
            if TRAY.with(|t| t.borrow().as_ref().is_some_and(|t| t.taskbar_created == msg && msg != 0)) {
                add_again();
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}
