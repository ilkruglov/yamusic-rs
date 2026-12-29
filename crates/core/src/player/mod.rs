//! Движок воспроизведения: очередь, сессия волны, предзагрузка и аудиопоток.

mod engine;
mod queue;
pub mod trailer;
mod wave_session;

use crate::api::{Account, Batch, Res, Track, WAVE};
use crate::audio::decode::Decoded;
use crate::audio::eq::EqParams;
use crate::audio::stream::Buf;
use std::collections::HashSet;
use std::sync::mpsc::{self, Sender, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use engine::Engine;
use wave_session::Resume;

#[derive(Clone, PartialEq, Default, Debug)]
pub enum Status {
    #[default]
    LoggedOut,
    Connecting,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ListKind {
    Playlist,
    Album,
    Artist,
    Likes,
    Tracks,
}

/// Что сейчас играет.
#[derive(Clone, PartialEq, Debug, Default)]
pub enum Source {
    #[default]
    Wave,
    /// Волна по станции: `artist:ID`, `track:ID`, `album:ID`, `playlist:UID_KIND`.
    Seed { station: String, header: String, title: String },
    List { kind: ListKind, id: String, title: String },
}

impl Source {
    pub fn station(&self) -> Option<&str> {
        match self {
            Source::Wave => Some(WAVE),
            Source::Seed { station, .. } => Some(station),
            Source::List { .. } => None,
        }
    }
}

/// Что играть, когда список закончится.
#[derive(Clone, Debug)]
pub enum After {
    Loop,
    Wave(Source),
}

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone, Default)]
pub struct Shared {
    pub status: Status,
    logout_pending: bool,
    pub uid: String,
    pub login: String,
    pub has_plus: bool,
    pub track: Option<Track>,
    pub source: Source,
    pub upcoming: Vec<Track>,
    pub playing: bool,
    /// Пауза по воле слушателя, а не ожидание следующего трека.
    pub paused: bool,
    pub likes_revision: i32,
    /// Текущий трек в «Не нравится».
    pub disliked: bool,
    pub loading: bool,
    pub position: f32,
    pub(super) track_generation: u64,
    pub(super) seek_request: u64,
    pub duration: f32,
    pub volume: f32,
    pub repeat: Repeat,
    pub shuffle: bool,
    pub audio_output_error: Option<(String, Instant)>,
    pub error: Option<(String, Instant)>,
    /// Трек продолжен с того места, где его оставили в прошлый раз: плеер виден сразу, на паузе.
    pub resumed: bool,
    /// Формат играющего файла: «MP3 320», «AAC».
    pub format: String,
    /// Сколько прослушиваний принял сервер: по нему обновляется история.
    pub plays_sent: u64,
}

impl Shared {
    pub fn next_repeat(&self) -> Repeat {
        match (self.repeat, self.source.station().is_some()) {
            (Repeat::Off, true) => Repeat::One,
            (_, true) => Repeat::Off,
            (Repeat::Off, false) => Repeat::All,
            (Repeat::All, false) => Repeat::One,
            (Repeat::One, false) => Repeat::Off,
        }
    }

    pub fn can_pause(&self) -> bool {
        self.playing || (self.loading && !self.paused)
    }
}

/// Как положение ползунка громкости переводится в усиление.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Loudness {
    Square,
    /// 50 дБ на всю шкалу: каждый шаг ползунка на слух одинаковый (#44).
    Decibels,
}

pub enum Cmd {
    #[cfg(all(windows, feature = "asio"))]
    Output(Option<String>, Box<dyn FnOnce(Option<String>, Option<String>) + Send>),
    #[cfg(all(windows, feature = "asio"))]
    AsioLimit(bool),
    Pause,
    Login(String),
    /// Обновить OAuth-токен в живой сессии без сброса текущего трека и очереди.
    UpdateToken(String),
    Logout,
    PlayPause,
    /// Снять с паузы (если уже играет — ничего не делать).
    Resume,
    Next,
    Prev,
    Seek(f32),
    #[cfg(target_os = "linux")]
    SeekTrack(String, i64),
    #[cfg(target_os = "linux")]
    SeekBy(f32),
    Volume(f32),
    /// Уровень мультимедиа на телефоне. Звук уже регулирует сама система.
    #[cfg(any(target_os = "android", test))]
    SystemVolume(i32, i32),
    Loudness(Loudness),
    LikeTrack(Track, Option<LikeCompleted>),
    Dislike(Option<LikeCompleted>),
    /// Дизлайк трека из меню или снять его, если уже стоит; трек не пропускается.
    DislikeTrack(Track, Option<LikeCompleted>),
    Wave(Source),
    /// Заново начать «Мою волну» с настройками (seeds `setting…`).
    TuneWave(Vec<String>),
    PlayList { source: Source, tracks: Vec<Track>, start: usize, after: After },
    /// Перейти к треку из очереди (индекс в `upcoming`).
    Jump(usize),
    Repeat(Repeat),
    Shuffle(bool),
    /// «Играть следующим» (`next`) или «Добавить в конец очереди».
    Enqueue { tracks: Vec<Track>, next: bool },
    /// Переключатель «Треки 18+».
    AllowExplicit(bool),
    /// Сколько треки перетекают друг в друга; ноль — без кроссфейда.
    Crossfade(Duration),
    /// Приложение закрывается: записать в Ynison, где остановились, и ответить.
    Leave(Sender<()>),
    /// Перевести воспроизведение на другое устройство (`Some(id)`) или забрать на это (`None`).
    TransferDevice(Option<String>, Box<dyn FnOnce(Res<()>) + Send>),
}

#[derive(Clone, PartialEq, Eq)]
struct PrefetchKey {
    id: String,
    quality: u8,
}

impl PrefetchKey {
    fn current(id: &str) -> Self {
        Self { id: id.to_owned(), quality: crate::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed) }
    }

    fn matches(&self, id: &str) -> bool {
        self.id == id && self.quality == crate::api::QUALITY.load(std::sync::atomic::Ordering::Relaxed)
    }
}

type Audio = (Arc<Buf>, Decoded, String);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reaction {
    Like,
    Dislike,
}

impl Reaction {
    fn applied(self, saved: Option<Self>, remove: bool) -> Option<Self> {
        if remove { saved.filter(|old| *old != self) } else { Some(self) }
    }
}

enum Msg {
    Cmd(Cmd),
    Trailer { generation: u64, tick: trailer::Tick },
    Seek { seconds: f32, track_generation: u64, request: u64 },
    Account(u64, Res<Account>),
    Likes(u64, Res<Vec<String>>),
    Dislikes(u64, Res<Vec<String>>),
    ReactionFinished { uid: String, id: String, seq: u64, kind: Reaction, remove: bool, result: Res<()> },
    Batch { res: Res<Batch>, replace: bool, gen: u64 },
    Audio { gen: u64, request: u64, res: Res<Audio> },
    Prefetch { request: u64, key: PrefetchKey, res: Res<Audio> },
    Resume(u64, Res<Option<Resume>>),
    Remote { request: u64, paused: bool, res: Res<Option<Resume>> },
    TransferOut { generation: u64, res: Res<()>, done: Box<dyn FnOnce(Res<()>) + Send> },
    Claimed { generation: u64, res: Res<Option<Resume>>, done: Box<dyn FnOnce(Res<()>) + Send> },
    PlaySent,
}

#[derive(Clone)]
struct AudioSender {
    channel: Sender<Msg>,
    #[cfg(all(windows, feature = "asio"))]
    wake: Option<Arc<std::os::windows::io::OwnedHandle>>,
}

impl From<Sender<Msg>> for AudioSender {
    fn from(channel: Sender<Msg>) -> Self {
        #[cfg(all(windows, feature = "asio"))]
        let wake = {
            use std::os::windows::io::{FromRawHandle, OwnedHandle};
            use windows_sys::Win32::System::Threading::CreateEventW;
            // Auto-reset: одно пробуждение достаточно для всех накопившихся команд.
            let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            (!handle.is_null()).then(|| Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) }))
        };
        Self { channel, #[cfg(all(windows, feature = "asio"))] wake }
    }
}

impl AudioSender {
    fn send(&self, msg: Msg) -> Result<(), ()> {
        self.channel.send(msg).map_err(|_| ())?;
        #[cfg(all(windows, feature = "asio"))]
        if let Some(event) = &self.wake {
            use std::os::windows::io::AsRawHandle;
            unsafe { windows_sys::Win32::System::Threading::SetEvent(event.as_raw_handle()); }
        }
        Ok(())
    }

    #[cfg(not(all(windows, feature = "asio")))]
    fn recv(&self, rx: &Receiver<Msg>, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        rx.recv_timeout(timeout)
    }

    #[cfg(all(windows, feature = "asio"))]
    fn recv(&self, rx: &Receiver<Msg>, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{Foundation::WAIT_FAILED, UI::WindowsAndMessaging::*};
        let deadline = Instant::now() + timeout;
        loop {
            // Обслуживаем HWND драйвера и окна COM на создавшем их потоке.
            // Ограничиваем пачку, чтобы поток также успевал принять команды плеера.
            unsafe {
                let mut msg = std::mem::zeroed();
                for _ in 0..32 {
                    if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 { break; }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            match rx.try_recv() {
                Ok(msg) => return Ok(msg),
                Err(mpsc::TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return Err(RecvTimeoutError::Timeout); }
            let Some(event) = &self.wake else { return rx.recv_timeout(remaining); };
            let handle = event.as_raw_handle();
            if unsafe { MsgWaitForMultipleObjectsEx(1, &handle, remaining.as_millis().max(1) as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE) } == WAIT_FAILED {
                return rx.recv_timeout(remaining);
            }
        }
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;
pub type LikeCompleted = Box<dyn FnOnce(&Track, bool, &Res<()>) + Send>;
type Job = Box<dyn FnOnce() + Send>;
pub type Likes = Arc<Mutex<HashSet<String>>>;

#[derive(Clone)]
pub struct Player {
    tx: AudioSender,
    source_request: Arc<Mutex<u64>>,
    shared: Arc<Mutex<Shared>>,
    likes: Likes,
    dislikes: Likes,
    pub eq: Arc<EqParams>,
}

impl Player {
    pub fn spawn(notify: Notify) -> Player {
        Self::spawn_with_output(notify, None, false)
    }

    pub fn spawn_with_output(notify: Notify, driver: Option<String>, limit: bool) -> Player {
        let (tx, rx) = mpsc::channel();
        let tx = AudioSender::from(tx);
        let shared = Arc::new(Mutex::new(Shared { volume: 0.6, ..Default::default() }));
        let likes: Likes = Default::default();
        let eq: Arc<EqParams> = Default::default();
        let dislikes: Likes = Default::default();
        let p = Player { source_request: Default::default(), tx: tx.clone(), shared: shared.clone(), likes: likes.clone(), dislikes: dislikes.clone(), eq: eq.clone() };
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let mut engine = Engine::new(tx, shared, likes, notify, eq);
                engine.dislikes = dislikes;
                engine.asio_driver = driver;
                engine.asio_limit = limit;
                engine.run(rx)
            })
            .expect("audio thread");
        p
    }

    pub fn send(&self, c: Cmd) {
        if matches!(c, Cmd::Pause | Cmd::PlayPause | Cmd::Login(_) | Cmd::Logout | Cmd::Jump(_) | Cmd::Next | Cmd::Prev | Cmd::Wave(_) | Cmd::TuneWave(_) | Cmd::PlayList { .. }) {
            let mut request = self.source_request.lock().unwrap();
            *request = request.wrapping_add(1);
            if matches!(c, Cmd::Login(_) | Cmd::Logout) {
                let mut s = self.shared.lock().unwrap();
                s.logout_pending |= matches!(c, Cmd::Logout);
                s.status = if s.logout_pending { Status::LoggedOut } else { Status::Connecting };
                s.error = None;
            }
            let _ = self.tx.send(Msg::Cmd(c));
        } else {
            let _ = self.tx.send(Msg::Cmd(c));
        }
    }

    pub fn begin_source_request(&self) -> u64 {
        let mut request = self.source_request.lock().unwrap();
        *request = request.wrapping_add(1);
        *request
    }

    pub fn is_current_request(&self, request: u64) -> bool {
        *self.source_request.lock().unwrap() == request
    }

    pub fn send_for_request(&self, request: u64, command: Cmd) -> bool {
        let current = self.source_request.lock().unwrap();
        *current == request && self.tx.send(Msg::Cmd(command)).is_ok()
    }

    /// Перед выходом: дождаться, пока Ynison запишет, где остановились, но не дольше 3 секунд.
    pub fn leave(&self) {
        let (done, wait) = mpsc::channel();
        self.send(Cmd::Leave(done));
        let _ = wait.recv_timeout(Duration::from_secs(3));
    }

    /// Сразу запоминаем выбранное время, иначе бегунок на миг вернётся к старой позиции.
    pub fn seek(&self, seconds: f32) -> Option<f32> {
        let mut s = self.shared.lock().unwrap();
        if !seconds.is_finite() || s.loading || s.track.is_none() || s.duration <= 0.0 {
            return None;
        }
        let seconds = seconds.clamp(0.0, s.duration);
        let request = s.seek_request.wrapping_add(1);
        self.tx.send(Msg::Seek { seconds, track_generation: s.track_generation, request }).ok()?;
        s.seek_request = request;
        s.position = seconds;
        Some(seconds)
    }

    /// Автоматический переход не отменяет более свежий выбор пользователя.
    pub fn trailer_tick(&self, state: &Shared, tick: trailer::Tick) {
        if !matches!(tick, trailer::Tick::Wait | trailer::Tick::Done { pause: false }) {
            let _ = self.tx.send(Msg::Trailer { generation: state.track_generation, tick });
        }
    }

    pub fn state(&self) -> Shared {
        let state = self.shared.lock().unwrap();
        if state.logout_pending {
            // Освобождение устройства может занять несколько циклов синхронизации окна.
            return Shared { volume: state.volume, ..Default::default() };
        }
        state.clone()
    }

    pub fn is_liked(&self, id: &str) -> bool {
        self.likes.lock().unwrap().contains(id)
    }

    pub fn is_disliked(&self, id: &str) -> bool {
        self.dislikes.lock().unwrap().contains(id)
    }
}

#[cfg(target_os = "linux")]
pub fn track_path(id: &str) -> String {
    use std::fmt::Write as _;
    let mut safe = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() {
            safe.push(char::from(byte));
        } else {
            write!(safe, "_{byte:02x}").unwrap();
        }
    }
    format!("/io/github/spolzermod/yamusic_rs/track/t{safe}")
}
