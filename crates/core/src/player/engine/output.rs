//! Аудиовыход движка: устройство, громкость, кроссфейд, зависания и восстановление.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rodio::{Sink, Source as _};

use crate::audio::ahead::Ahead;
use crate::audio::decode::Decoded;
use crate::audio::eq::Eq;
use crate::audio::fade::Fade;
use crate::audio::stream::Buf;
use crate::config::log;
use crate::player::{Loudness, Repeat};

use super::{Engine, End};

pub(super) enum Output {
    #[cfg(test)]
    Test(crate::audio::output::Output),
    System {
        stream: crate::audio::output::Output,
        #[cfg(windows)]
        device: rodio::cpal::platform::WasapiDevice,
        #[cfg(windows)]
        observed_default: Option<rodio::cpal::platform::WasapiDevice>,
        #[cfg(windows)]
        last_progress: Option<(Duration, Instant)>,
        #[cfg(windows)]
        retry_default: Instant,
    },
    #[cfg(all(windows, feature = "asio"))]
    Asio(crate::audio::asio::Stream),
}

impl Output {
    pub(super) fn sample_rate(&self) -> u32 {
        match self {
            #[cfg(test)]
            Self::Test(stream) => stream.sample_rate(),
            Self::System { stream, .. } => stream.sample_rate(),
            #[cfg(all(windows, feature = "asio"))]
            Self::Asio(stream) => stream.sample_rate(),
        }
    }

    pub(super) fn track_sink(&mut self, track: impl rodio::Source<Item = f32> + Send + 'static, volume: f32) -> Result<Sink, String> {
        match self {
            #[cfg(test)]
            Self::Test(stream) => {
                let sink = stream.sink();
                sink.pause();
                sink.set_volume(volume);
                sink.append(track);
                Ok(sink)
            }
            Self::System { stream, .. } => {
                let sink = stream.sink();
                sink.pause();
                sink.set_volume(volume);
                sink.append(track);
                Ok(sink)
            }
            #[cfg(all(windows, feature = "asio"))]
            Self::Asio(stream) => Ok(stream.sink(track, volume)),
        }
    }

    #[cfg(windows)]
    fn needs_reopen(&mut self, playing_position: Option<Duration>) -> bool {
        match self {
            #[cfg(test)]
            Self::Test(_) => false,
            Self::System { device, observed_default, last_progress, retry_default, .. } => {
                // Поток WASAPI может остановиться при прежнем идентификаторе устройства.
                let now = Instant::now();
                match (*last_progress, playing_position) {
                    (Some((previous, since)), Some(pos)) if previous == pos => {
                        if now.duration_since(since) >= Duration::from_secs(3) {
                            return true;
                        }
                    }
                    (_, position) => *last_progress = position.map(|pos| (pos, now)),
                }
                let next = system_device();
                if next != *observed_default {
                    *observed_default = next;
                    return true;
                }
                // Проверяем освободившийся выход до остановки работающего.
                if observed_default.as_ref() != Some(device) && now >= *retry_default {
                    *retry_default = now + Duration::from_secs(10);
                    if next.is_some_and(|target| open_system_device(target, None).is_ok()) {
                        return true;
                    }
                }
                use rodio::cpal::{platform::DeviceInner, traits::HostTrait};
                observed_default.as_ref() != Some(device)
                    && !rodio::cpal::default_host().output_devices().is_ok_and(|mut devices| {
                        devices.any(|d| matches!(d.as_inner(), DeviceInner::Wasapi(d) if d == device))
                    })
            }
            #[cfg(feature = "asio")]
            Self::Asio(stream) => stream.needs_reopen(),
        }
    }
}

#[cfg(windows)]
fn system_device() -> Option<rodio::cpal::platform::WasapiDevice> {
    use rodio::cpal::{platform::DeviceInner, traits::HostTrait};
    match rodio::cpal::default_host().default_output_device()?.into_inner() {
        DeviceInner::Wasapi(device) => Some(device),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

fn open_output(asio_driver: Option<&str>, rate: Option<u32>) -> Result<Output, String> {
    #[cfg(all(windows, feature = "asio"))]
    if let Some(name) = asio_driver {
        return crate::audio::asio::Stream::open(name, rate).map(Output::Asio);
    }
    #[cfg(not(all(windows, feature = "asio")))]
    let _ = (asio_driver, rate);
    #[cfg(windows)]
    {
        open_system_output(None)
    }
    #[cfg(not(windows))]
    {
        use rodio::cpal::traits::HostTrait;
        let host = rodio::cpal::default_host();
        let open = crate::audio::output::Output::open;
        let stream = host.default_output_device().ok_or(rodio::StreamError::NoDevice)
            .and_then(|dev| open(&dev));
        #[cfg(target_os = "linux")]
        let stream = stream.or_else(|err| open_server_output(&host).ok_or(err));
        #[cfg(not(target_os = "linux"))]
        let stream = stream.or_else(|err| host.output_devices().ok().and_then(|mut devices| devices.find_map(|dev| open(&dev).ok())).ok_or(err));
        let stream = stream.map_err(|e| format!("Не удалось открыть системный аудиовыход: {e}"))?;
        Ok(Output::System { stream })
    }
}

#[cfg(windows)]
fn open_system_output(previous: Option<rodio::cpal::platform::WasapiDevice>) -> Result<Output, String> {
    use rodio::cpal::{platform::DeviceInner, traits::HostTrait};
    let default = system_device();
    first_system_output(previous, default.clone(), || {
        rodio::cpal::default_host().output_devices().into_iter().flatten().filter_map(|device| {
            #[allow(unreachable_patterns)]
            match device.into_inner() { DeviceInner::Wasapi(d) => Some(d), _ => None }
        })
    }, |device| open_system_device(device, default.clone()))
}

#[cfg(any(windows, test))]
fn first_system_output<D: Clone + PartialEq, O, I: IntoIterator<Item = D>>(previous: Option<D>, default: Option<D>,
    others: impl FnOnce() -> I, open: impl FnMut(D) -> Result<O, String>) -> Result<O, String> {
    let mut open = open;
    let mut tried = Vec::new();
    let mut error = String::from("Системный аудиовыход недоступен");
    let mut try_device = |device: D| {
        if tried.contains(&device) { return None; }
        tried.push(device.clone());
        open(device).map_err(|e| error = e).ok()
    };
    if let Some(output) = previous.into_iter().chain(default).find_map(&mut try_device) { return Ok(output); }
    others().into_iter().find_map(try_device).ok_or(error)
}

#[cfg(test)]
#[test]
fn system_falls_back_to_third_device_in_order() {
    let mut tried = Vec::new();
    let out = first_system_output(Some("old"), Some("busy"), || ["busy", "old", "free"], |d| {
        tried.push(d);
        if d == "free" { Ok(d) } else { Err(d.to_string()) }
    });
    assert_eq!(out.as_deref(), Ok("free"));
    assert_eq!(tried, ["old", "busy", "free"]);
}

#[cfg(windows)]
fn open_system_device(
    device: rodio::cpal::platform::WasapiDevice,
    observed_default: Option<rodio::cpal::platform::WasapiDevice>,
) -> Result<Output, String> {
    let dev = rodio::Device::from(device.clone());
    let stream = open_surround(&dev).map(Ok).unwrap_or_else(|| crate::audio::output::Output::open(&dev))
        .map_err(|e| format!("Не удалось открыть системный аудиовыход: {e}"))?;
    Ok(Output::System { stream, device, observed_default, last_progress: None, retry_default: Instant::now() + Duration::from_secs(10) })
}

/// Многоканальные выходы Windows (виртуальные 7.1 у гарнитур) искажают f32, а i32 играют чисто: cpal#892.
#[cfg(windows)]
fn open_surround(dev: &rodio::Device) -> Option<crate::audio::output::Output> {
    use rodio::cpal::SampleFormat;
    use rodio::DeviceTrait;
    let def = dev.default_output_config().ok()?;
    if def.channels() <= 2 || def.sample_format() == SampleFormat::I32 {
        return None;
    }
    let rate = def.sample_rate();
    let cfg = dev
        .supported_output_configs()
        .ok()?
        .find(|c| c.sample_format() == SampleFormat::I32 && c.channels() == def.channels() && c.min_sample_rate() <= rate && rate <= c.max_sample_rate())?
        .with_sample_rate(rate);
    let out = crate::audio::output::Output::open_with(dev, cfg).ok()?;
    log(format!("аудиовыход: {} каналов, i32", def.channels()));
    Some(out)
}

/// ALSA-«default» на системе с PipeWire или PulseAudio смотрит на карту, которую сервер звука
/// уже занял, и открыть её нельзя. Тогда звук идёт через сам сервер: плагином pipewire или
/// pulse. Сырые карты (`hw:…`) не берём: это тот самый HDMI, из-за которого звук открывают
/// только по умолчанию (#53).
#[cfg(target_os = "linux")]
fn open_server_output(host: &rodio::cpal::Host) -> Option<crate::audio::output::Output> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    let mut pulse = None;
    for dev in host.devices().ok()? {
        let Ok(name) = dev.name() else { continue };
        if name != "pipewire" && name != "pulse" {
            continue;
        }
        match crate::audio::output::Output::open(&dev) {
            Ok(out) => {
                log(format!("аудиовыход: {name}"));
                if name == "pipewire" {
                    return Some(out);
                }
                pulse = Some(out);
            }
            Err(e) => log(format!("аудиовыход {name}: {e}")),
        }
    }
    pulse
}

/// Что сказать, когда звуковой выход не открылся.
#[cfg(windows)]
pub(super) const NO_OUTPUT: &str = "Не найдено аудиоустройство";
#[cfg(target_os = "linux")]
pub(super) const NO_OUTPUT: &str = "Не открылся ни один звуковой выход. Для PipeWire нужен pipewire-alsa";
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) const NO_OUTPUT: &str = "Не найдено аудиоустройство";

/// Сколько позиция может стоять на месте у играющего скачанного трека.
const STALL_LIMIT: Duration = Duration::from_secs(3);

/// Если выход снова сломался быстрее этого, не переоткрываем его, а ставим паузу до Play.
const BROKEN_AGAIN: Duration = Duration::from_secs(30);

impl Engine {
    pub(super) fn sink(&self) -> Option<&Sink> {
        self.sink.as_ref()
    }

    pub(super) fn ensure_audio(&mut self, rate: Option<u32>) -> Result<(), String> {
        #[cfg(all(windows, feature = "asio"))]
        if rate != self.track_rate && matches!(&self.audio, Some(Output::Asio(s)) if Some(s.sample_rate()) != rate) {
            self.fading = None;
            self.sink = None;
            self.audio = None;
        }
        #[cfg(all(windows, feature = "asio"))]
        if matches!(self.audio, Some(Output::System { .. })) && self.asio_driver.is_some() {
            // После автоматического перехода на WASAPI повторяем попытку между треками.
            // Во время кроссфейда системный поток ещё играет предыдущий трек.
            if self.sink.is_none() && self.fade_in.is_zero() {
                if let Ok(output) = open_output(self.asio_driver.as_deref(), rate) {
                    self.audio = Some(output);
                    self.sh().audio_output_error = None;
                }
            }
        }
        if self.audio.is_none() {
            self.audio = Some(match open_output(self.asio_driver.as_deref(), rate) {
                #[cfg(windows)]
                Err(error) if self.asio_driver.is_some() => {
                    let system = open_system_output(None)
                        .map_err(|e| format!("{error}. Системный выход недоступен: {e}"))?;
                    self.output_error(format!("{error}. Используется системный выход"));
                    system
                }
                output => {
                    let output = output?;
                    self.sh().audio_output_error = None;
                    output
                }
            });
        }
        self.track_rate = rate;
        Ok(())
    }

    pub(super) fn gain(&self) -> f32 {
        let v = self.volume;
        match self.loudness {
            Loudness::Square => v * v,
            Loudness::Decibels if v <= 0.0 => 0.0,
            Loudness::Decibels => 10f32.powf((v - 1.0) * 50.0 / 20.0),
        }
    }

    pub(super) fn apply_volume(&self) {
        let gain = self.gain();
        for s in self.sink().into_iter().chain(&self.fading) {
            s.set_volume(gain);
        }
    }

    /// Источник для звука: эквалайзер, декодирование наперёд и затухание для кроссфейда.
    pub(super) fn source(&mut self, src: Decoded, fade_in: Duration) -> impl rodio::Source<Item = f32> + Send + 'static {
        self.fade_out = Arc::default();
        let rate = self.audio.as_ref().map_or_else(|| src.sample_rate(), Output::sample_rate);
        let eq = Eq::new(src, self.eq.clone());
        Fade::new(Ahead::new(eq, rate), fade_in, self.fade_out.clone())
    }

    pub(super) fn next_decoder(&self) -> Option<&Decoded> {
        let (key, (_, decoder, _)) = self.prefetch.as_ref()?;
        key.matches(&self.q.queue.front()?.id).then_some(decoder)
    }

    /// Пора ли начать кроссфейд: до конца трека осталось его время и следующий трек уже скачан.
    pub(super) fn crossfade_due(&self) -> bool {
        if self.crossfade.is_zero() || !self.loaded || self.paused || self.fading.is_some() || self.q.repeat == Repeat::One {
            return false;
        }
        if self.current_buf.as_ref().is_some_and(|buf| !buf.done() || buf.error().is_some()) { return false; }
        let Some(next) = self.next_decoder() else { return false };
        #[cfg(all(windows, feature = "asio"))]
        let asio = matches!(self.audio, Some(Output::Asio(_)));
        #[cfg(not(all(windows, feature = "asio")))]
        let asio = false;
        if !rates_can_overlap(asio, self.track_rate.unwrap_or(0), next.sample_rate()) { return false; }
        let fade = self.crossfade.as_secs_f32();
        let duration = self.sh().duration;
        duration > 3.0 * fade && duration - self.pos() <= fade
    }

    /// Прошлый трек уходит в отдельный звуковой поток и затухает, а следующий начинается в новом.
    pub(super) fn start_crossfade(&mut self) {
        let Some(old) = self.sink.take() else { return };
        self.fade_out.start(self.crossfade);
        self.fade_in = self.crossfade;
        // advance() глушит затухающий поток через stop_audio(), поэтому он отдаётся после.
        self.advance(End::Finished);
        self.fading = Some(old);
    }


    pub(super) fn pos(&self) -> f32 {
        if let Some(pos) = self.held_pos { return pos; }
        if !self.loaded {
            if let Some((_, pos)) = self.resume_at.as_ref().filter(|(id, _)| self.q.current.as_ref().is_some_and(|t| &t.id == id)) {
                return *pos;
            }
        }
        (self.position_base + self.sink().map(Sink::get_pos).unwrap_or_default()).as_secs_f32()
    }

    pub(super) fn attach(&mut self, buf: Arc<Buf>, pos: Duration) -> Result<(), String> {
        let decoder = Decoded::open(buf.reader())?;
        self.attach_decoder(decoder, pos, Duration::ZERO)
    }

    pub(super) fn attach_decoder(&mut self, mut decoder: Decoded, mut pos: Duration, fade_in: Duration) -> Result<(), String> {
        if !pos.is_zero() {
            if let Err(e) = decoder.try_seek(pos) {
                let message = format!("Не удалось восстановить позицию: {e}");
                if self.loaded { return Err(message); }
                // Перемотка пришла до загрузки. Сам трек можно воспроизвести с начала.
                log(message);
                decoder = Decoded::open(self.current_buf.as_ref().ok_or("Нет данных трека")?.reader())?;
                pos = Duration::ZERO;
            }
        }
        #[cfg(all(windows, feature = "asio"))]
        if let Some(Output::Asio(stream)) = &self.audio { stream.set_limit(self.asio_limit); }
        let track = self.source(decoder, fade_in);
        let gain = self.gain();
        let sink = self.audio.as_mut().ok_or("Аудиовыход недоступен")?.track_sink(track, gain)?;
        self.sink = None;
        if !self.paused {
            sink.play();
        }
        self.sink = Some(sink);
        self.position_base = pos;
        self.held_pos = None;
        Ok(())
    }

    pub(super) fn output_error(&mut self, message: String) {
        log(format!("audio output: {message}"));
        self.sh().audio_output_error = Some((message, Instant::now()));
    }


    #[cfg(windows)]
    pub(super) fn change_output(&mut self, driver: Option<String>, manual: bool) {
        let rate = self.track_rate.filter(|_| self.loaded);
        if self.paused || !self.loaded {
            self.release_output();
            match open_output(driver.as_deref(), rate) {
                Ok(_) => {
                    self.asio_driver = driver;
                    self.sh().audio_output_error = None;
                }
                Err(e) => self.output_error(e),
            }
            return;
        }
        let previous = match &self.audio {
            Some(Output::System { device, .. }) => Some(device.clone()),
            _ => None,
        };
        self.release_output();
        let pos = self.held_pos.unwrap_or(0.0);
        let result = open_output(driver.as_deref(), rate);
        let mut error = None;
        let output = match result {
            Ok(out) => Some(out),
            Err(e) => {
                error = Some(e);
                let old = self.asio_driver.as_deref();
                let restored = if manual && old.is_some() && old != driver.as_deref() {
                    open_output(old, rate).ok()
                } else { None };
                restored.or_else(|| {
                    let system = open_system_output(if manual { previous } else { None }).ok()?;
                    if let Some(message) = &mut error { message.push_str(". Используется системный выход"); }
                    Some(system)
                })
            }
        };
        self.audio = output;
        // Используем уже открытый поток. Предпочтение меняется только после успешного seek.
        let restored = self.audio.is_some() && self.current_buf.clone().is_some_and(|buf| {
            self.attach(buf, Duration::from_secs_f32(pos)).map_err(|e| {
                error = Some(e);
            }).is_ok()
        });
        if !restored {
            self.release_output();
            self.held_pos = Some(pos);
            self.pause();
            self.publish_status();
            self.output_error(error.unwrap_or_else(|| NO_OUTPUT.into()));
        } else if let Some(message) = error {
            self.output_error(message);
        } else {
            self.asio_driver = driver;
            self.sh().audio_output_error = None;
        }
        if manual { self.broke_at = None; }
    }

    #[cfg(windows)]
    pub(super) fn check_output(&mut self) {
        if self.audio.is_none() || self.out_checked.elapsed() < Duration::from_millis(750) { return; }
        self.out_checked = Instant::now();
        let complete = self.current_buf.as_ref().is_some_and(|buf| buf.done());
        let pos = self.sink().filter(|_| self.loaded && !self.paused && complete).map(Sink::get_pos);
        if self.audio.as_mut().is_some_and(|out| out.needs_reopen(pos)) {
            self.change_output(self.asio_driver.clone(), false);
            (self.notify)();
        }
    }

    pub(super) fn check_stall(&mut self) {
        let pos = self.pos();
        let playing = self.loaded
            && !self.paused
            && self.current_buf.as_ref().is_some_and(|b| b.done())
            && self.sink().is_some_and(|s| !s.empty());
        if !playing || pos != self.stall.0 {
            self.stall = (pos, Instant::now());
            return;
        }
        if self.stall.1.elapsed() < STALL_LIMIT {
            return;
        }
        log(format!("звук встал на {pos:.1} с, выход переоткрывается"));
        self.stall = (pos, Instant::now());
        self.reopen_output(pos, true);
    }

    pub(super) fn check_broken(&mut self) {
        if !matches!(&self.audio, Some(Output::System { stream, .. }) if stream.broken()) {
            return;
        }
        let again = self.broke_at.is_some_and(|at| at.elapsed() < BROKEN_AGAIN);
        self.broke_at = Some(Instant::now());
        let pos = self.pos();
        log(if again { "выход сломался снова, пауза до Play" } else { "выход сломался, переоткрывается" });
        self.reopen_output(pos, !again);
    }

    fn reopen_output(&mut self, pos: f32, available: bool) {
        self.release_output();
        if !self.loaded {
            return;
        }
        if !available || !self.restore_at(pos) {
            self.held_pos = Some(pos);
            if !self.paused {
                self.paused = true;
                self.publish_status();
                if let Some(l) = &mut self.wave.listen {
                    l.stop();
                    l.pause = true;
                }
            }
            (self.notify)();
        }
    }

    pub(super) fn restore_at(&mut self, pos: f32) -> bool {
        let Some(buf) = self.current_buf.clone() else { return false };
        let Ok(src) = Decoded::open(buf.reader()) else { return false };
        let result = self.ensure_audio(Some(src.sample_rate()))
            .and_then(|()| self.attach_decoder(src, Duration::from_secs_f32(pos), Duration::ZERO));
        if let Err(e) = result {
            self.output_error(e);
            self.release_output();
            self.held_pos = Some(pos);
            return false;
        }
        true
    }

    pub(super) fn stop_audio(&mut self) {
        self.sink = None;
        self.fading = None;
        self.loaded = false;
        self.position_base = Duration::ZERO;
        self.held_pos = None;
    }

    pub(super) fn release_output(&mut self) {
        if self.loaded && self.audio.is_some() {
            if let Some(sink) = self.sink() { sink.pause(); }
            self.held_pos = Some(self.pos());
        }
        self.sink = None;
        self.fading = None;
        self.audio = None;
    }
}

fn rates_can_overlap(asio: bool, current: u32, next: u32) -> bool {
    !asio || current == next
}

#[test]
fn only_asio_drains_before_rate_change() {
    assert!(!rates_can_overlap(true, 44100, 48000));
    assert!(rates_can_overlap(false, 44100, 48000));
    assert!(rates_can_overlap(true, 44100, 44100));
}
